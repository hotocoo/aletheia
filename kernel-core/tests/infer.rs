//! Host proofs for the inference engine (ADR-273): the fixed-point functions against the
//! host's floating point, the GGUF reader against hostile files, and the engine against what
//! llama.cpp answers for a real model (`docs/evidence/infer001/`).

use kernel_core::appliance::{self, Door, Input, Machine, NoDoor, PROMPT};
use kernel_core::crew::{Crew, Hooks};
use kernel_core::crypto::sha256;
use kernel_core::fixmath::{
    exp_neg_q30, f32_bits_to_fixed, fixed_to_f32_bits, isqrt_u64, sin_cos_q30, ONE_Q30,
};
use kernel_core::ggmlquant::decode_block;
use kernel_core::gguf::{self, Encoding, ModelRefusal};
use kernel_core::infer::{Engine, Stop, MIN_PART_WEIGHTS, PROMPT_CAP, W_FRAC};
use kernel_core::infersuite::{build_model, build_stored, infer_suite, Stored, N_CTX, SEED};
use kernel_core::netguard::SECRET_LEN;
use kernel_core::storage::{BlockDevice, MemBlockDevice, StorageError, BLOCK_SIZE};
use kernel_core::tcp::{build_segment, Segment, SYN};
use kernel_core::tcpnet::{dialer, LinkError, ServerLink, LISTEN_BACKLOG};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};

/// Counts every byte this thread ever asks the allocator for. Gross, not net: a buffer that is
/// allocated and freed inside one token still counts, because on a kernel heap it still costs.
struct Counting;

thread_local! {
    static ALLOCATED: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: every call is forwarded unchanged to the system allocator; the counter is a
// thread-local `Cell` with a const initialiser, so touching it allocates nothing.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATED.try_with(|a| a.set(a.get() + layout.size()));
        // SAFETY: the caller's contract is the system allocator's.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from `System.alloc` with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

fn allocated() -> usize {
    ALLOCATED.with(|a| a.get())
}

/// The real model the engine is compared on: karpathy's TinyStories 260K, as GGUF
/// (`third_party/stories260K.pin`).
const MODEL: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/models/stories260K.gguf");
const MODEL_SHA256: &str = "270cba1bd5109f42d03350f60406024560464db173c0e387d91f0426d3bd256d";
/// What llama.cpp answered (`docs/evidence/infer001/make_reference.py`).
const REFERENCE: &str = include_str!("../../docs/evidence/infer001/reference.txt");
/// Context the comparison runs with: room for the longest reference line.
const CTX: usize = 512;
/// Generated positions at which the engine's most likely token is llama.cpp's, of all of them.
const TOP1_AGREEMENT: (usize, usize) = (3199, 3200);
/// Prompts whose whole continuation is byte-identical to llama.cpp's, of all of them. One
/// near-tie sends the two down different stories for good, so this is the stricter count.
const IDENTICAL_CONTINUATIONS: (usize, usize) = (15, 16);
/// The gap between llama.cpp's two highest logits, in thousandths, below which the engine
/// choosing the other one is not a disagreement about the model.
const NEAR_TIE_MILLI: u32 = 5;

/// The same model as llama.cpp's own quantiser writes it (ADR-279): `llama-quantize --pure`,
/// llama.cpp 0.8.0, `Q8_0` and `Q4_0` (`third_party/stories260K.pin`). Each file holds three
/// encodings: the blocks, halves for `ffn_down` (172 wide, not a whole number of blocks, so the
/// quantiser falls back), and singles for the gain vectors.
struct Quantised {
    file: &'static str,
    sha256: &'static str,
    /// What the model's matrices are stored as.
    enc: Encoding,
    /// SHA-256 of the engine's weights loaded from llama.cpp's own dequantisation of the file
    /// (`llama-quantize --allow-requantize --pure FILE TWIN F32`): the decoded file must give
    /// the engine exactly those weights.
    twin_weights: &'static str,
    /// SHA-256 of that twin file, which the reference names.
    twin_sha256: &'static str,
    /// What llama.cpp answered for that dequantised twin (`make_reference.py TWIN`).
    reference: &'static str,
    top1: (usize, usize),
    identical: (usize, usize),
}

const QUANTISED: [Quantised; 2] = [
    Quantised {
        file: concat!(env!("CARGO_MANIFEST_DIR"), "/models/stories260K-q8_0.gguf"),
        sha256: "ff8701a45da28293b7af11a695ab33575b692e9b109a2eae6238c906c31415da",
        enc: Encoding::Q8_0,
        twin_weights: "ca946858d56f1ee0ab7f7db7c553f203a13f15943a0dc485712fc840f28b1c88",
        twin_sha256: "1299383c18466baf604cefe489d94bc9d3cdc13b2b30756888809d2d0435fb05",
        reference: include_str!("../../docs/evidence/infer001/reference-q8_0.txt"),
        top1: (3200, 3200),
        identical: (16, 16),
    },
    Quantised {
        file: concat!(env!("CARGO_MANIFEST_DIR"), "/models/stories260K-q4_0.gguf"),
        sha256: "d6eafc51d502a0fb7c2a30f0cf17395302502196b0ac3bd4df1ee90a6b56480c",
        enc: Encoding::Q4_0,
        twin_weights: "8686f385e770fb10420ed3a29fdf40d8e6a10837547ee14b991dd1498b265523",
        twin_sha256: "c09e6f1988f2e542ac5ce648f3a72346fb1c985ff26e709113226ced3a43632a",
        reference: include_str!("../../docs/evidence/infer001/reference-q4_0.txt"),
        top1: (3198, 3200),
        identical: (14, 16),
    },
];

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn ids(s: &str) -> Vec<u32> {
    s.split(',').map(|t| t.parse().unwrap()).collect()
}

fn engine() -> Engine {
    Engine::load(std::fs::read(MODEL).unwrap(), CTX).unwrap()
}

fn reference(kind: &str) -> Vec<Vec<&'static str>> {
    REFERENCE
        .lines()
        .filter(|l| l.starts_with(kind))
        .map(|l| l.split(' ').skip(1).collect())
        .collect()
}

#[test]
fn the_model_is_the_pinned_one() {
    let digest = sha256(&std::fs::read(MODEL).unwrap());
    assert_eq!(hex(MODEL_SHA256), digest);
    assert!(REFERENCE.contains(MODEL_SHA256));
}

#[test]
fn every_reference_prompt_tokenizes_as_llama_cpp_does() {
    let mut e = engine();
    let lines = reference("tok");
    assert!(!lines.is_empty());
    for line in lines {
        let prompt = hex(line[0]);
        assert_eq!(
            e.encode(&prompt).unwrap(),
            ids(line[1]),
            "prompt {:?}",
            String::from_utf8_lossy(&prompt)
        );
    }
}

/// What one model's greedy generation measures against llama.cpp's answers for it.
#[derive(Debug, PartialEq)]
struct Agreement {
    /// Generated positions where the engine's most likely token is llama.cpp's, of all.
    top1: (usize, usize),
    /// Prompts whose whole continuation is byte-identical, of all.
    identical: (usize, usize),
    /// Disagreements at positions where llama.cpp's two highest logits are more than
    /// [`NEAR_TIE_MILLI`] apart: a disagreement about the model, not a near tie.
    beyond_tie: usize,
    /// llama.cpp's widest margin at any disagreement, in thousandths.
    widest: u32,
    /// Activations the engine clamped.
    saturations: u64,
}

/// Run every `gen` line of `reference` through `e`, teacher-forced and free-running.
fn agreement(mut e: Engine, reference: &str) -> Agreement {
    let lines: Vec<Vec<&str>> = reference
        .lines()
        .filter(|l| l.starts_with("gen"))
        .map(|l| l.split(' ').skip(1).collect())
        .collect();
    assert!(!lines.is_empty());
    let (mut agree, mut total, mut identical) = (0usize, 0usize, 0usize);
    let (mut beyond_tie, mut widest) = (0usize, 0u32);
    for line in &lines {
        let (prompt, text, want, margins) =
            (hex(line[0]), hex(line[1]), ids(line[2]), ids(line[3]));
        let prompt_tokens = e.encode(&prompt).unwrap().len();
        assert_eq!(e.encode(&prompt).unwrap(), &want[..prompt_tokens]);

        // Teacher-forced: the engine is shown llama.cpp's own sequence and asked, at every
        // generated position, which token comes next.
        e.reset();
        for (i, &id) in want[..want.len() - 1].iter().enumerate() {
            e.advance(id).unwrap();
            if i + 1 >= prompt_tokens {
                total += 1;
                let got = e.argmax();
                if got != want[i + 1] {
                    // Counted where llama.cpp itself could tell the two tokens apart.
                    let margin = margins[i + 1 - prompt_tokens];
                    beyond_tie += (margin > NEAR_TIE_MILLI) as usize;
                    widest = widest.max(margin);
                }
                agree += (got == want[i + 1]) as usize;
            }
        }

        // Free-running: the engine continues the prompt on its own.
        let mut out = Vec::new();
        let done = e
            .generate(&prompt, want.len() - prompt_tokens, |b| {
                out.extend_from_slice(b)
            })
            .unwrap();
        assert_eq!(done.stop, Stop::Limit);
        identical += (out == text) as usize;
    }
    let measured = Agreement {
        top1: (agree, total),
        identical: (identical, lines.len()),
        beyond_tie,
        widest,
        saturations: e.saturations,
    };
    println!("{measured:?}");
    measured
}

#[test]
fn greedy_generation_agrees_with_llama_cpp() {
    // Integer arithmetic has one answer, so these are exact on every host.
    let measured = agreement(engine(), REFERENCE);
    assert_eq!(measured.top1, TOP1_AGREEMENT);
    assert_eq!(measured.identical, IDENTICAL_CONTINUATIONS);
    assert_eq!(measured.beyond_tie, 0);
    assert_eq!(measured.saturations, 0);
}

#[test]
fn a_quantised_model_loads_to_the_weights_llama_cpp_dequantises_it_to() {
    for q in QUANTISED {
        let file = std::fs::read(q.file).unwrap();
        assert_eq!(hex_of(&sha256(&file)), q.sha256, "{}", q.file);
        let m = gguf::parse(&file).unwrap();
        let stored: Vec<Encoding> = m.weights.iter().map(|s| s.enc).collect();
        for enc in [q.enc, Encoding::F16, Encoding::F32] {
            assert!(stored.contains(&enc), "{} holds no {enc:?}", q.file);
        }
        let e = Engine::load(file, CTX).unwrap();
        assert_eq!(hex_of(&e.weights_digest()), q.twin_weights, "{}", q.file);
    }
}

/// llama.cpp's CPU product for block weights also quantises the activations, so on the
/// quantised file itself it answers by its own arithmetic (ADR-279 records the figure). The
/// like-for-like measure is the twin: the same weights, which the engine has bit for bit.
#[test]
fn greedy_generation_on_a_quantised_model_agrees_with_llama_cpp() {
    for q in QUANTISED {
        assert!(q.reference.contains(q.twin_sha256), "{}", q.file);
        let e = Engine::load(std::fs::read(q.file).unwrap(), CTX).unwrap();
        let measured = agreement(e, q.reference);
        assert_eq!(measured.top1, q.top1, "{}", q.file);
        assert_eq!(measured.identical, q.identical, "{}", q.file);
        assert_eq!(measured.beyond_tie, 0, "{}", q.file);
        assert_eq!(measured.saturations, 0, "{}", q.file);
    }
}

#[test]
fn every_half_decodes_to_the_single_of_the_same_value() {
    // IEEE-754 binary16: a sign, five exponent bits biased by 15, ten mantissa bits.
    const MANTISSA_BITS: u32 = 10;
    const EXP_MASK: u16 = 0x1f;
    const SIGN: u16 = 0x8000;
    const BIAS: i32 = 15;
    let hidden = (1u32 << MANTISSA_BITS) as f64;
    let ulp_exp = |e: i32| e - BIAS - MANTISSA_BITS as i32;
    let mut out = [0u32; 1];
    for bits in 0..=u16::MAX {
        let exp = (bits >> MANTISSA_BITS) & EXP_MASK;
        let mant = (bits & ((1 << MANTISSA_BITS) - 1)) as f64;
        decode_block(Encoding::F16, &bits.to_le_bytes(), &mut out);
        let got = f32::from_bits(out[0]);
        // The half's value by the definition, exact in a double and in a single.
        let value = match exp {
            EXP_MASK => {
                assert!(got.is_nan(), "{bits:#06x}");
                continue;
            }
            0 => mant * 2f64.powi(ulp_exp(1)),
            e => (hidden + mant) * 2f64.powi(ulp_exp(e as i32)),
        };
        let value = if bits & SIGN != 0 { -value } else { value };
        assert_eq!(got as f64, value, "{bits:#06x}");
        // And through the engine's conversion, as a weight read from a single would be.
        assert_eq!(
            f32_bits_to_fixed(out[0], W_FRAC),
            f32_bits_to_fixed((value as f32).to_bits(), W_FRAC)
        );
    }
}

#[test]
fn generating_on_the_real_model_allocates_nothing() {
    let mut e = engine();
    let before = allocated();
    let done = e.generate(b"Once upon a time", 64, |_| {}).unwrap();
    assert_eq!(allocated() - before, 0, "{done:?}");
}

#[test]
fn the_boot_suite_passes_on_the_host_too() {
    let mut names = Vec::new();
    let hired = hire(3);
    let n = infer_suite(hired.crew, &mut allocated, |_, passed, name| {
        assert!(passed, "inference invariant failed on the host: {name}");
        names.push(name);
    })
    .expect("the inference suite holds on the host");
    assert_eq!(n as usize, names.len());
}

#[test]
fn exp_matches_the_host_floating_point() {
    for i in 0..=22_000 {
        let x = i as f64 / 1000.0;
        let got = exp_neg_q30((x * ONE_Q30 as f64) as i64) as f64 / ONE_Q30 as f64;
        assert!((got - (-x).exp()).abs() < 2e-8, "exp(-{x}) = {got}");
    }
}

#[test]
fn sine_and_cosine_match_the_host_floating_point() {
    // Out to the angle the last position of a 4096-token context turns through.
    for i in 0..=40_960 {
        let a = i as f64 / 10.0;
        let (s, c) = sin_cos_q30((a * ONE_Q30 as f64) as i64);
        let (s, c) = (s as f64 / ONE_Q30 as f64, c as f64 / ONE_Q30 as f64);
        // 2 pi is held to 30 fractional bits, so the error grows with the turns taken.
        let tolerance = 2e-8 + a * 1e-9;
        assert!((s - a.sin()).abs() < tolerance, "sin({a}) = {s}");
        assert!((c - a.cos()).abs() < tolerance, "cos({a}) = {c}");
    }
}

#[test]
fn the_integer_square_root_is_the_floor() {
    let mut v = 0u64;
    for i in 0..200_000u64 {
        let r = isqrt_u64(v) as u128;
        assert!(
            r * r <= v as u128 && (r + 1) * (r + 1) > v as u128,
            "isqrt({v})"
        );
        v = v
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(i | 1);
    }
}

#[test]
fn weights_convert_as_the_host_floating_point_reads_them() {
    let mut bits = 1u32;
    for _ in 0..200_000 {
        bits = bits.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let f = f32::from_bits(bits);
        let got = f32_bits_to_fixed(bits, W_FRAC);
        if !f.is_finite() {
            assert_eq!(got, None);
            continue;
        }
        let want = (f as f64 * (1u64 << W_FRAC) as f64).round();
        if want.abs() < 1e18 {
            assert_eq!(got, Some(want as i64), "{f}");
        }
    }
    for v in [-8_388_607, -1025, -1, 1, 3, 1024, 8_388_607] {
        assert_eq!(f32::from_bits(fixed_to_f32_bits(v, 10)), v as f32 / 1024.0);
    }
}

/// Small deterministic generator (splitmix64), the shape the other campaigns use.
struct Gen(u64);

impl Gen {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: usize) -> usize {
        self.next() as usize % n
    }
}

/// A hostile model file is refused or run, never trusted: thousands of fixtures with bytes
/// overwritten and tails cut off go through the reader, the loader and a generation, and none
/// may panic, read out of bounds or overflow (the test profile checks arithmetic).
#[test]
fn a_hostile_model_file_never_panics_the_engine() {
    let seed = std::env::var("ALETHEIA_PROPERTY_SEED")
        .ok()
        .and_then(|v| u64::from_str_radix(v.trim_start_matches("0x"), 16).ok())
        .unwrap_or(0xA1E7_0210_5EED);
    let cases = std::env::var("ALETHEIA_PROPERTY_CASES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(32)
        * 64;
    // Every encoding the reader takes, the decoders' index arithmetic included (ADR-279).
    let models = [
        Stored::Singles,
        Stored::As(Encoding::F16),
        Stored::As(Encoding::Q8_0),
        Stored::As(Encoding::Q4_0),
    ]
    .map(|stored| {
        let model = build_stored(SEED, stored);
        let header = gguf::parse(&model).unwrap().token_embd.off;
        (model, header)
    });
    let mut g = Gen(seed);
    let (mut refused, mut ran) = (0usize, [0usize; 4]);
    for case in 0..cases {
        let (model, header) = (
            &models[case % models.len()].0,
            models[case % models.len()].1,
        );
        // Mostly the header, where every length and offset lives; sometimes the weights.
        let edits: Vec<(usize, u8)> = (0..1 + g.below(4))
            .map(|_| {
                let span = if g.below(8) == 0 { model.len() } else { header };
                (g.below(span), g.next() as u8)
            })
            .collect();
        let cut = if g.below(6) == 0 {
            g.below(model.len())
        } else {
            model.len()
        };
        let mut hostile = model[..cut].to_vec();
        for &(at, byte) in &edits {
            if at < hostile.len() {
                hostile[at] = byte;
            }
        }
        // Every other case computes on its blocks (ADR-281): rows read from blocks at run time.
        let load = if (case / models.len()).is_multiple_of(2) {
            Engine::load
        } else {
            Engine::load_on_blocks
        };
        let outcome = catch_unwind(AssertUnwindSafe(|| match load(hostile, N_CTX) {
            Ok(mut e) => {
                let _ = e.generate(b"ab cd z?", N_CTX, |_| {});
                let _ = e.encode(&[0xff; PROMPT_CAP]);
                true
            }
            Err(_) => false,
        }));
        match outcome {
            Ok(true) => ran[case % models.len()] += 1,
            Ok(false) => refused += 1,
            Err(payload) => {
                eprintln!(
                    "PROPERTY FAILURE campaign=infer seed=0x{seed:016x} case={case} cut={cut} edits={edits:?}"
                );
                std::panic::resume_unwind(payload);
            }
        }
    }
    println!("hostile models: {refused} refused, {ran:?} ran by encoding");
    // Every encoding's decoder ran on mutated files, not only its parser.
    assert!(refused > 0 && ran.iter().all(|&n| n > 0));
}

#[test]
fn a_model_that_is_not_a_model_is_refused_by_name() {
    assert_eq!(gguf::parse(b"").err(), Some(ModelRefusal::Magic));
    assert_eq!(gguf::parse(b"GGU").err(), Some(ModelRefusal::Magic));
    assert_eq!(gguf::parse(&[0u8; 4096]).err(), Some(ModelRefusal::Magic));
    assert_eq!(gguf::parse(b"GGUF").err(), Some(ModelRefusal::Truncated));
}

/// The prompt the live gate types on every CPU's serial line, and the digest of the tokens
/// the answer holds when it runs to the end of a 512-token context. `scripts/infer-e2e.sh`
/// reads both from here, so the three CPUs are held to the value this host computes.
const SERIAL_PROMPT: &str = "Once upon a time";
const SERIAL_DIGEST: &str = "fa0cfed627cbd935f7c2c9287933e63558a7909bfd2f2d5b801326be4e086a3e";
/// The same prompt's answer from the `Q4_0` model (ADR-279), which `scripts/infer-e2e.sh`
/// also boots: the digest, and how the answer's first line begins.
const SERIAL_Q4_DIGEST: &str = "20410e0a1b8ba3ce3d21808fc8216b5bd033889aedeb931d5542fe8d12f7a107";
const SERIAL_Q4_OPENS: &str =
    ", there was a little girl named Lily. She loved to play outside in the sun. One day, she found a small box";

/// The same prompt's answer from the model larger than the heap (ADR-281), which
/// `scripts/infer-e2e.sh` boots on every CPU: the digest to the end of its 128-token context,
/// and how the answer's first line begins.
const SERIAL_LARGE_DIGEST: &str =
    "a8c78506a67bf8d3ba1087f59d3f2f3a8dd348bdc81a75076b98a1c9aae54679";
const SERIAL_LARGE_OPENS: &str =
    ", there was a little girl named Lily. She loved to play outside and explore the world";

/// The mark every line of model output is written behind.
const MODEL_VOICE: &str = match std::str::from_utf8(appliance::MODEL_LINE) {
    Ok(mark) => mark,
    Err(_) => panic!("the model's mark is text"),
};
/// Bytes reserved for a scripted session's transcript.
const TRANSCRIPT_CAP: usize = 1 << 16;

/// A serial line with a script on it, a clock that ticks once a millisecond per reading, and
/// this thread's allocation counter for a heap.
struct Scripted {
    script: Vec<u8>,
    typed: usize,
    /// Reads that find the line idle once the script is typed, before it closes.
    idle: usize,
    /// The allocation counter at the first and at the latest idle read: every look at the
    /// network lies between them.
    idle_heap: Option<(usize, usize)>,
    out: Vec<u8>,
    clock: u64,
}

impl Scripted {
    fn new(script: &[u8]) -> Self {
        Scripted {
            script: script.to_vec(),
            typed: 0,
            idle: 0,
            idle_heap: None,
            // Room for the whole transcript up front: a transcript that grew would be counted
            // as the engine's allocation.
            out: Vec::with_capacity(TRANSCRIPT_CAP),
            clock: 0,
        }
    }
    fn idling(mut self, reads: usize) -> Self {
        self.idle = reads;
        self
    }
    fn transcript(&self) -> String {
        String::from_utf8_lossy(&self.out).into_owned()
    }
}

impl Machine for Scripted {
    fn input(&mut self) -> Input {
        let byte = self.script.get(self.typed).copied();
        self.typed += 1;
        match byte {
            Some(b) => Input::Byte(b),
            None if self.typed <= self.script.len() + self.idle => {
                let heap = allocated();
                self.idle_heap = Some((self.idle_heap.map_or(heap, |(first, _)| first), heap));
                Input::Idle
            }
            None => Input::Closed,
        }
    }
    fn output(&mut self, bytes: &[u8]) {
        self.out.extend_from_slice(bytes);
    }
    fn now_ns(&mut self) -> u64 {
        self.clock += 1_000_000;
        self.clock
    }
    fn used_bytes(&mut self) -> usize {
        assert!(self.out.len() < TRANSCRIPT_CAP);
        allocated()
    }
}

fn volume(model: &[u8]) -> MemBlockDevice {
    let mut dev = MemBlockDevice::new(model.len().div_ceil(BLOCK_SIZE));
    for (i, chunk) in model.chunks(BLOCK_SIZE).enumerate() {
        let mut block = [0u8; BLOCK_SIZE];
        block[..chunk.len()].copy_from_slice(chunk);
        dev.poke(i, block);
    }
    dev
}

fn hex_of(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn a_model_volume_is_recognised_and_a_blank_one_is_not() {
    assert!(appliance::volume_is_model(&volume(
        &std::fs::read(MODEL).unwrap()
    )));
    assert!(!appliance::volume_is_model(&MemBlockDevice::new(4)));
    assert!(!appliance::volume_is_model(&MemBlockDevice::new(0)));
}

#[test]
fn a_quantised_model_volume_answers_over_the_serial_line() {
    let file = std::fs::read(QUANTISED[1].file).unwrap();
    let dev = volume(&file);
    let before = dev.snapshot();
    let mut script = SERIAL_PROMPT.as_bytes().to_vec();
    script.push(b'\n');
    let mut m = Scripted::new(&script);
    assert_eq!(appliance::run(&dev, &mut m, &mut NoDoor), Ok(()));
    let t = m.transcript();
    let want = Engine::load(file, appliance::CTX_CAP)
        .unwrap()
        .generate(SERIAL_PROMPT.as_bytes(), usize::MAX, |_| {})
        .unwrap();
    assert_eq!(hex_of(&want.digest), SERIAL_Q4_DIGEST);
    assert_eq!(want.stop, Stop::ContextFull);
    assert!(t.contains(&format!("\n| {SERIAL_Q4_OPENS}")), "{t}");
    assert!(t.contains(" 0 B allocated, 0 clamps, digest "), "{t}");
    assert!(t.contains(SERIAL_Q4_DIGEST), "{t}");
    assert_ne!(SERIAL_Q4_DIGEST, SERIAL_DIGEST);
    assert!(dev.snapshot() == before);
}

#[test]
fn the_machine_answers_a_prompt_over_its_serial_line() {
    let dev = volume(&std::fs::read(MODEL).unwrap());
    let before = dev.snapshot();
    // A typo rubbed out, a blank line, the prompt, then a line longer than the engine reads.
    let mut script = b"\r\nOnce upon a tim\x7fme\r\n".to_vec();
    script.extend_from_slice(&[b'x'; PROMPT_CAP + 1]);
    script.push(b'\n');
    let mut m = Scripted::new(&script);
    assert_eq!(appliance::run(&dev, &mut m, &mut NoDoor), Ok(()));
    let t = m.transcript();

    let want = engine()
        .generate(SERIAL_PROMPT.as_bytes(), usize::MAX, |_| {})
        .unwrap();
    assert_eq!(hex_of(&want.digest), SERIAL_DIGEST);
    assert_eq!(want.stop, Stop::ContextFull);
    assert!(t.contains("[infer] MODEL VOLUME: 290 blocks"), "{t}");
    assert!(
        t.contains("[infer] model: llama, 5 layers x 64 wide, 8 heads (4 key/value), vocabulary 512, context 512 of 2048"),
        "{t}"
    );
    assert!(t.contains("[infer] READY\ninfer> "), "{t}");
    assert!(
        t.contains("\n| , there was a little girl named Lily."),
        "{t}"
    );
    assert!(
        t.contains(&format!(
            "[infer] {} prompt + {} new tokens, stop ContextFull, ",
            want.prompt_tokens, want.new_tokens
        )),
        "{t}"
    );
    assert!(t.contains(" 0 B allocated, 0 clamps, digest "), "{t}");
    assert!(t.contains(&hex_of(&want.digest)), "{t}");
    assert!(t.contains("[infer] refused: PromptTooLong"), "{t}");
    assert!(t.ends_with(std::str::from_utf8(PROMPT).unwrap()), "{t}");
    // Every line is the machine's, the operator's echo, or the model's behind its mark.
    for line in t.lines() {
        assert!(
            line.starts_with("[infer] ") || line.starts_with("infer> ") || line.starts_with("| "),
            "unattributed line {line:?}"
        );
    }
    // The mode reads its volume and never writes it.
    assert!(dev.snapshot() == before);
}

#[test]
fn a_refused_model_stops_the_machine_and_leaves_the_volume_alone() {
    let mut model = std::fs::read(MODEL).unwrap();
    model[4] = 9; // a container version nobody speaks
    let dev = volume(&model);
    let before = dev.snapshot();
    let mut m = Scripted::new(b"Once upon a time\n");
    assert_eq!(
        appliance::run(&dev, &mut m, &mut NoDoor),
        Err(ModelRefusal::Version)
    );
    let t = m.transcript();
    assert!(
        t.contains("[infer] MODEL REFUSED: Version - the volume is untouched"),
        "{t}"
    );
    assert!(!t.contains("READY") && !t.contains("infer> "), "{t}");
    assert!(dev.snapshot() == before);
    assert!(dev.num_blocks() > 0);
}

/// A volume that records which blocks were read from it.
struct Watched<'a> {
    dev: &'a MemBlockDevice,
    highest: Cell<usize>,
    reads: Cell<usize>,
}

impl<'a> Watched<'a> {
    fn new(dev: &'a MemBlockDevice) -> Self {
        Watched {
            dev,
            highest: Cell::new(0),
            reads: Cell::new(0),
        }
    }
}

impl BlockDevice for Watched<'_> {
    fn num_blocks(&self) -> usize {
        self.dev.num_blocks()
    }
    fn read_block(&self, idx: usize, buf: &mut [u8]) -> Result<(), StorageError> {
        self.highest.set(self.highest.get().max(idx));
        self.reads.set(self.reads.get() + 1);
        self.dev.read_block(idx, buf)
    }
    fn write_block(&mut self, _idx: usize, _buf: &[u8]) -> Result<(), StorageError> {
        panic!("the inference mode never writes its volume")
    }
    fn flush(&mut self) -> Result<(), StorageError> {
        panic!("the inference mode never writes its volume")
    }
}

/// A model at the start of a disk far larger than itself, as a disk in a real machine is: only
/// the model's own blocks are read, and the volume's size is no reason to refuse it.
#[test]
fn only_the_model_is_read_from_a_volume_larger_than_it() {
    let model = std::fs::read(MODEL).unwrap();
    let model_blocks = model.len().div_ceil(BLOCK_SIZE);
    let volume_blocks = 2 * appliance::MODEL_CAP / BLOCK_SIZE;
    let mut dev = MemBlockDevice::new(volume_blocks);
    for (i, chunk) in model.chunks(BLOCK_SIZE).enumerate() {
        let mut block = [0u8; BLOCK_SIZE];
        block[..chunk.len()].copy_from_slice(chunk);
        dev.poke(i, block);
    }
    // Whatever else is on the disk is not the model's and is not looked at.
    for i in model_blocks..volume_blocks {
        dev.poke(i, [0xEE; BLOCK_SIZE]);
    }
    let watched = Watched::new(&dev);
    assert!(appliance::volume_is_model(&watched));
    let mut e = appliance::load(&watched).unwrap();
    assert_eq!(watched.highest.get(), model_blocks - 1);
    let done = e
        .generate(SERIAL_PROMPT.as_bytes(), usize::MAX, |_| {})
        .unwrap();
    assert_eq!(hex_of(&done.digest), SERIAL_DIGEST);
}

/// A header longer than the first read (a real vocabulary is) is read in a prefix that doubles
/// until it fits. The fixture gets a metadata key the engine does not read, sized so that the
/// data section stays on its alignment.
#[test]
fn a_header_larger_than_the_first_read_is_read_in_full() {
    let model = build_model(SEED);
    let parsed = gguf::parse(&model).unwrap();
    let directory = model
        .windows(b"token_embd.weight".len())
        .position(|w| w == b"token_embd.weight")
        .unwrap()
        - 8;
    let mut padding_key = Vec::new();
    padding_key.extend_from_slice(&7u64.to_le_bytes());
    padding_key.extend_from_slice(b"padding");
    padding_key.extend_from_slice(&9u32.to_le_bytes()); // array
    padding_key.extend_from_slice(&0u32.to_le_bytes()); // of u8
    let header = padding_key.len() + 8;
    let payload = (3 * appliance::PROBE_BYTES).next_multiple_of(32) + 32 - header % 32;
    padding_key.extend_from_slice(&(payload as u64).to_le_bytes());
    padding_key.resize(header + payload, 0x5a);
    assert_eq!(padding_key.len() % 32, 0);

    let mut big = model[..directory].to_vec();
    big.extend_from_slice(&padding_key);
    big.extend_from_slice(&model[directory..]);
    let keys = u64::from_le_bytes(big[16..24].try_into().unwrap()) + 1;
    big[16..24].copy_from_slice(&keys.to_le_bytes());
    assert_eq!(
        gguf::parse(&big).unwrap().token_embd.off,
        parsed.token_embd.off + padding_key.len()
    );

    let dev = volume(&big);
    let watched = Watched::new(&dev);
    let mut e = appliance::load(&watched).unwrap();
    assert!(watched.reads.get() > appliance::PROBE_BYTES / BLOCK_SIZE);
    let want = Engine::load(model, N_CTX)
        .unwrap()
        .generate(b"ab cd", 24, |_| {})
        .unwrap();
    assert_eq!(e.generate(b"ab cd", 24, |_| {}).unwrap(), want);

    // The same file cut inside its header is refused as cut short, not as too large.
    let cut = volume(&big[..2 * appliance::PROBE_BYTES]);
    assert_eq!(appliance::load(&cut).err(), Some(ModelRefusal::Truncated));
}

/// A model larger than the engine will hold is refused from its header alone: its tensors are
/// never read. The bound is lowered below the real model's size to meet it with a small file.
#[test]
fn a_model_over_the_bound_is_refused_before_its_tensors_are_read() {
    let model = std::fs::read(MODEL).unwrap();
    let cap = model.len() / 2;
    let dev = volume(&model);
    let watched = Watched::new(&dev);
    assert_eq!(
        appliance::load_within(&watched, cap).err(),
        Some(ModelRefusal::NoMemory)
    );
    assert!(watched.highest.get() < cap.div_ceil(BLOCK_SIZE));
    // The same bound when the header itself does not fit under it.
    assert_eq!(
        appliance::load_within(&watched, BLOCK_SIZE).err(),
        Some(ModelRefusal::NoMemory)
    );
}

/// A model that is not stored as singles costs the heap its file and four bytes for every
/// element decoded (ADR-279): the bound counts both, refuses before a tensor is read, and the
/// loader reserves both at once, so the model is never copied to make room.
#[test]
fn a_quantised_model_is_bounded_by_what_it_decodes_to_and_never_copied() {
    let file = std::fs::read(QUANTISED[1].file).unwrap();
    let m = gguf::parse(&file).unwrap();
    let (extent, decoded) = (m.extent(), m.decoded_bytes());
    let whole = extent.next_multiple_of(BLOCK_SIZE);
    assert!(decoded > extent);
    let dev = volume(&file);

    // Fits as a file, not once decoded.
    let watched = Watched::new(&dev);
    assert_eq!(
        appliance::load_within(&watched, extent + decoded - 1).err(),
        Some(ModelRefusal::NoMemory)
    );
    assert!(watched.highest.get() < extent / BLOCK_SIZE);

    // What the engine allocates for itself, given a buffer that already has the room.
    let mut ready = Vec::with_capacity(whole + decoded);
    ready.extend_from_slice(&file);
    ready.resize(whole, 0);
    let before = allocated();
    drop(Engine::load(ready, appliance::CTX_CAP).unwrap());
    let engine_own = allocated() - before;

    // The loader adds its probes and one buffer of file and room: a second copy of the model
    // would be another `whole`.
    let before = allocated();
    drop(appliance::load_within(&dev, extent + decoded).unwrap());
    let loader = allocated() - before - engine_own;
    assert!(
        loader < appliance::PROBE_BYTES + whole + decoded + whole / 2,
        "{loader}"
    );
    assert!(loader >= whole + decoded, "{loader}");
}

/// A model larger than the kernel heap (ADR-281): the published 15M-parameter TinyStories,
/// `Q4_0`, 19 MB (`third_party/stories260K.pin`). Decoded it would be about 98 MB.
const LARGE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/models/stories15M-q4_0.gguf");
const LARGE_SHA256: &str = "66967fbece6dbe97886593fdbb73589584927e29119ec31f08090732d1861739";
/// SHA-256 of the engine's weights from that file: the same decoded or on its blocks.
const LARGE_WEIGHTS: &str = "b109f6e95b153c1a992b8bd887ee84ff55dcbf575bef53b3c4a68cf8f8a51aee";
/// Tokens a test generates on it: few, because the campaign runs unoptimised.
const LARGE_TOKENS: usize = 4;

/// Computing on blocks is the same arithmetic on the same weights (ADR-281): the real model
/// larger than the heap and every fixture encoding yield the same weights digest and the same
/// tokens on their blocks as decoded, and generating on blocks allocates nothing.
#[test]
fn a_model_computed_on_its_blocks_is_the_model_decoded() {
    let large = std::fs::read(LARGE).unwrap();
    assert_eq!(hex_of(&sha256(&large)), LARGE_SHA256);
    let mut cases: Vec<(Vec<u8>, &[u8], usize)> = vec![(large, b"Once upon a time", 64)];
    for enc in [Encoding::F16, Encoding::Q8_0, Encoding::Q4_0] {
        cases.push((build_stored(SEED, Stored::As(enc)), b"ab cd", N_CTX));
    }
    for (i, (file, prompt, ctx)) in cases.into_iter().enumerate() {
        let mut decoded = Engine::load(file.clone(), ctx).unwrap();
        let mut blocks = Engine::load_on_blocks(file, ctx).unwrap();
        assert!(!decoded.on_blocks() && blocks.on_blocks());
        assert_eq!(
            decoded.weights_digest(),
            blocks.weights_digest(),
            "case {i}"
        );
        if i == 0 {
            assert_eq!(hex_of(&blocks.weights_digest()), LARGE_WEIGHTS);
        }
        let want = decoded.generate(prompt, LARGE_TOKENS, |_| {}).unwrap();
        let before = allocated();
        let got = blocks.generate(prompt, LARGE_TOKENS, |_| {}).unwrap();
        assert_eq!(
            allocated(),
            before,
            "case {i}: generating on blocks allocates nothing"
        );
        assert_eq!(got, want, "case {i}");
    }
}

/// Host threads standing in for a machine's other processors, until this is dropped.
struct Hired {
    crew: &'static Crew,
    stay: &'static AtomicBool,
}

impl Drop for Hired {
    fn drop(&mut self) {
        self.stay.store(false, Ordering::SeqCst);
    }
}

fn hire(members: usize) -> Hired {
    let crew: &'static Crew = Box::leak(Box::new(Crew::new(Hooks {
        wake: || {},
        sleep: |_| std::thread::sleep(std::time::Duration::from_micros(50)),
        now_ns: || 0,
        stuck: || {},
    })));
    let stay: &'static AtomicBool = Box::leak(Box::new(AtomicBool::new(true)));
    for _ in 0..members {
        std::thread::spawn(|| crew.serve(|| stay.load(Ordering::SeqCst)));
    }
    while crew.processors() < members + 1 {
        std::thread::yield_now();
    }
    Hired { crew, stay }
}

/// Who computes a row changes nothing (ADR-283): the real models give the tokens and clamps of one
/// processor when their products are cut between several, whatever the number, at the size the
/// machines cut at and at the smallest there is, and the caller still allocates nothing.
#[test]
fn a_model_computed_by_several_processors_is_the_model_computed_by_one() {
    const PROMPT: &[u8] = b"Once upon a time";
    for (path, tokens) in [(MODEL, 24), (LARGE, LARGE_TOKENS)] {
        let file = std::fs::read(path).unwrap();
        let mut e = Engine::load_on_blocks(file, CTX).unwrap();
        let want = e.generate(PROMPT, tokens, |_| {}).unwrap();
        let clamps = e.saturations;
        for (members, min_part) in [(1, MIN_PART_WEIGHTS), (3, MIN_PART_WEIGHTS), (6, 1)] {
            let hired = hire(members);
            let crew = hired.crew;
            e.employ(crew, min_part);
            let before = allocated();
            let got = e.generate(PROMPT, tokens, |_| {}).unwrap();
            assert_eq!(allocated(), before, "{path}, {members} members");
            assert_eq!(got, want, "{path}, {members} members");
            assert_eq!(e.saturations, clamps, "{path}: no clamp before, none after");
            // The small model can be over before a sleeping thread wakes; the large one cannot.
            if path == LARGE {
                assert!(crew.helped() > 0, "{members} members did nothing");
            }
        }
    }
}

/// Equal largest values: the first row wins however the rows are cut, as a greedy sampler picks.
#[test]
fn a_tie_across_processors_goes_to_the_first_row() {
    let mut e = Engine::load(build_model(SEED), N_CTX).unwrap();
    let hired = hire(2);
    e.employ(hired.crew, 1);
    // Nothing placed: the state is zero, so every row's value is zero and all of them tie.
    assert_eq!(e.argmax(), 0);
}

/// What the live gate holds every CPU to on the model larger than the heap: the host's answer
/// to the serial prompt, computed here on the decoded weights (the same weights, by digest).
#[test]
fn the_large_models_answer_is_the_one_the_gate_pins() {
    let mut e = Engine::load(std::fs::read(LARGE).unwrap(), appliance::CTX_CAP).unwrap();
    let mut text = Vec::new();
    let done = e
        .generate(SERIAL_PROMPT.as_bytes(), usize::MAX, |b| {
            text.extend_from_slice(b)
        })
        .unwrap();
    assert_eq!((done.prompt_tokens, done.new_tokens), (5, 123));
    assert_eq!(done.stop, Stop::ContextFull);
    assert_eq!(hex_of(&done.digest), SERIAL_LARGE_DIGEST);
    assert!(text.starts_with(SERIAL_LARGE_OPENS.as_bytes()));
    assert_eq!(e.saturations, 0);
}

/// A model past the bound asks the machine for room (ADR-281): first its file and decoded copy,
/// then its file alone, computed on its blocks; refused from its header when neither is given.
/// On blocks, the loader's one buffer is the file: the model is never copied.
#[test]
fn a_model_past_the_bound_asks_for_room_and_is_computed_on_its_blocks_or_refused() {
    let file = std::fs::read(QUANTISED[1].file).unwrap();
    let m = gguf::parse(&file).unwrap();
    let whole = m.extent().next_multiple_of(BLOCK_SIZE);
    let (decoded, kept) = (m.room_bytes(false), m.room_bytes(true));
    assert!(kept < decoded);
    let dev = volume(&file);
    let cap = m.extent() / 2;

    let mut asked = Vec::new();
    let watched = Watched::new(&dev);
    let refused = appliance::load_grown(&watched, cap, &mut |b| {
        asked.push(b);
        false
    });
    assert_eq!(refused.err(), Some(ModelRefusal::NoMemory));
    assert_eq!(asked, [whole + decoded, whole + kept]);
    assert!(
        watched.highest.get() < m.extent() / BLOCK_SIZE,
        "no tensor block read"
    );

    let grown = appliance::load_grown(&dev, cap, &mut |b| b == whole + decoded).unwrap();
    assert!(!grown.on_blocks());

    // What the engine allocates for itself, given a buffer that already has the room.
    let mut ready = Vec::with_capacity(whole + kept);
    ready.extend_from_slice(&file);
    ready.resize(whole, 0);
    let before = allocated();
    drop(Engine::load_on_blocks(ready, appliance::CTX_CAP).unwrap());
    let engine_own = allocated() - before;

    let before = allocated();
    let e = appliance::load_grown(&dev, cap, &mut |b| b == whole + kept).unwrap();
    let loader = allocated() - before - engine_own;
    assert!(e.on_blocks());
    assert_eq!(hex_of(&e.weights_digest()), QUANTISED[1].twin_weights);
    // The probes and one buffer of file and vector room: a second copy would be another file.
    assert!(
        loader < appliance::PROBE_BYTES + whole + kept + whole / 2,
        "{loader}"
    );
    assert!(loader >= whole + kept, "{loader}");
}

/// The fixture or the real model with metadata inserted ahead of its first key: `kv` is one or
/// more whole key/value records. A padding key the engine does not read rounds the insertion up
/// to the file's alignment, so the data section stays where its directory says it is.
fn with_metadata(model: &[u8], kv: &[u8], records: u64) -> Vec<u8> {
    const KEYS_AT: usize = 16;
    const FIRST_KEY_AT: usize = 24;
    const ALIGNMENT: usize = 32;
    let mut pad = Vec::new();
    pad.extend_from_slice(&12u64.to_le_bytes());
    pad.extend_from_slice(b"aletheia.pad");
    pad.extend_from_slice(&9u32.to_le_bytes()); // an array
    pad.extend_from_slice(&0u32.to_le_bytes()); // of u8
    let fill = (ALIGNMENT - (kv.len() + pad.len() + 8) % ALIGNMENT) % ALIGNMENT;
    pad.extend_from_slice(&(fill as u64).to_le_bytes());
    pad.resize(pad.len() + fill, 0);
    assert_eq!((kv.len() + pad.len()) % ALIGNMENT, 0);

    let keys = u64::from_le_bytes(model[KEYS_AT..FIRST_KEY_AT].try_into().unwrap());
    let mut out = model[..KEYS_AT].to_vec();
    out.extend_from_slice(&(keys + records + 1).to_le_bytes());
    out.extend_from_slice(kv);
    out.extend_from_slice(&pad);
    out.extend_from_slice(&model[FIRST_KEY_AT..]);
    out
}

/// `aletheia.serve.port` as a record whose value is `value` of GGUF type `kind`.
fn serve_key(kind: u32, value: &[u8]) -> Vec<u8> {
    let key = gguf::SERVE_PORT_KEY;
    let mut kv = (key.len() as u64).to_le_bytes().to_vec();
    kv.extend_from_slice(key);
    kv.extend_from_slice(&kind.to_le_bytes());
    kv.extend_from_slice(value);
    kv
}

const GGUF_U16: u32 = 2;
const GGUF_U32: u32 = 4;
const GGUF_I32: u32 = 5;
const GGUF_BOOL: u32 = 7;
const GGUF_STRING: u32 = 8;

fn asking(model: &[u8], port: u32) -> Vec<u8> {
    with_metadata(model, &serve_key(GGUF_U32, &port.to_le_bytes()), 1)
}

#[test]
fn a_model_asks_to_be_served_in_one_key_and_anything_else_there_is_not_a_port() {
    use gguf::ServeKey;
    let model = build_model(SEED);
    let serve = |kind: u32, value: &[u8]| {
        gguf::parse(&with_metadata(&model, &serve_key(kind, value), 1))
            .unwrap()
            .serve
    };
    assert_eq!(gguf::parse(&model).unwrap().serve, ServeKey::Absent);
    assert_eq!(
        serve(GGUF_U32, &7777u32.to_le_bytes()),
        ServeKey::Port(7777)
    );
    assert_eq!(serve(GGUF_U16, &443u16.to_le_bytes()), ServeKey::Port(443));
    assert_eq!(
        serve(GGUF_I32, &65535i32.to_le_bytes()),
        ServeKey::Port(65535)
    );
    assert_eq!(serve(GGUF_U32, &0u32.to_le_bytes()), ServeKey::Malformed);
    assert_eq!(
        serve(GGUF_U32, &65536u32.to_le_bytes()),
        ServeKey::Malformed
    );
    assert_eq!(serve(GGUF_I32, &(-1i32).to_le_bytes()), ServeKey::Malformed);
    assert_eq!(serve(GGUF_BOOL, &[1]), ServeKey::Malformed);
    let mut text = 4u64.to_le_bytes().to_vec();
    text.extend_from_slice(b"7777");
    assert_eq!(serve(GGUF_STRING, &text), ServeKey::Malformed);
    // The key changes nothing else: the same model, the same tokens.
    let want = Engine::load(model.clone(), N_CTX)
        .unwrap()
        .generate(b"ab cd", 24, |_| {})
        .unwrap();
    let got = Engine::load(asking(&model, 7777), N_CTX)
        .unwrap()
        .generate(b"ab cd", 24, |_| {})
        .unwrap();
    assert_eq!(got, want);
    // A file cut inside the key is cut short, like any other.
    let cut = with_metadata(&model, &serve_key(GGUF_U32, &7777u32.to_le_bytes()), 1);
    assert_eq!(
        gguf::parse(&cut[..24 + 8 + 19 + 4 + 2]).err(),
        Some(ModelRefusal::Truncated)
    );
}

/// A door over a scripted peer, which counts how often it was opened.
struct PeerDoor {
    link: &'static dialer::Dialer,
    opened: usize,
}

impl PeerDoor {
    fn calling(question: &'static [u8]) -> Self {
        PeerDoor {
            link: Box::leak(Box::new(dialer::Dialer::asking(
                dialer::Peer::Asks,
                question,
                appliance::NET_REPLY_CAP,
            ))),
            opened: 0,
        }
    }
}

impl Door for PeerDoor {
    fn open(&mut self) -> Result<&'static dyn ServerLink, &'static str> {
        self.opened += 1;
        Ok(self.link)
    }
    fn iss(&mut self, _: [u8; 4], _: u16, _: [u8; 4], _: u16) -> u32 {
        dialer::LISTENER_ISS
    }
    fn seed(&mut self) -> &'static str {
        "a test"
    }
}

/// Serial reads that find the line idle: each is one look at the network.
const LOOKS: usize = 64;
const NET_PROMPT: &[u8] = b"Once upon a time\n";

/// A wire on which strangers' SYNs fill the backlog before the scripted peer is heard.
struct Crowded {
    peer: &'static dialer::Dialer,
    strangers: core::cell::Cell<u8>,
}

impl ServerLink for Crowded {
    fn recv_from(
        &self,
        spins: u64,
        protocol: u8,
        out: &mut [u8],
    ) -> Result<Option<(usize, [u8; 6])>, LinkError> {
        let n = self.strangers.get();
        if usize::from(n) == LISTEN_BACKLOG {
            return self.peer.recv_from(spins, protocol, out);
        }
        self.strangers.set(n + 1);
        let syn = Segment {
            seq: 1,
            ack: 0,
            flags: SYN,
            window: 512,
            payload: &[],
        };
        let wire = build_segment(
            out,
            1,
            [10, 0, 2, 100 + n],
            dialer::LISTENER,
            dialer::CALLER_PORT,
            dialer::LISTEN_PORT,
            &syn,
        )
        .ok_or(LinkError::TooLong)?;
        Ok(Some((wire.len(), [n; 6])))
    }
    fn send_to(&self, station: [u8; 6], datagram: &[u8]) -> Result<(), LinkError> {
        self.peer.send_to(station, datagram)
    }
    fn local_ip(&self) -> [u8; 4] {
        dialer::LISTENER
    }
}

/// [`PeerDoor`] on a machine with entropy: a cookie key, and a count of sequence numbers asked
/// for, which a keyed listener never does.
struct KeyedDoor {
    wire: &'static Crowded,
    asked_iss: usize,
}

impl Door for KeyedDoor {
    fn open(&mut self) -> Result<&'static dyn ServerLink, &'static str> {
        Ok(self.wire)
    }
    fn iss(&mut self, _: [u8; 4], _: u16, _: [u8; 4], _: u16) -> u32 {
        self.asked_iss += 1;
        dialer::LISTENER_ISS
    }
    fn seed(&mut self) -> &'static str {
        "a test"
    }
    fn cookie_key(&mut self) -> Option<[u8; SECRET_LEN]> {
        Some([0x5A; SECRET_LEN])
    }
}

/// The inference mode's listener with SYN cookies on (ADR-305): behind a full backlog the peer
/// is answered statelessly, returns the cookie, and gets its tokens.
#[test]
fn the_keyed_listener_of_the_mode_serves_a_peer_behind_a_full_backlog() {
    let dev = volume(&asking(
        &std::fs::read(MODEL).unwrap(),
        dialer::LISTEN_PORT as u32,
    ));
    let peer = PeerDoor::calling(NET_PROMPT).link;
    let mut door = KeyedDoor {
        wire: Box::leak(Box::new(Crowded {
            peer,
            strangers: Default::default(),
        })),
        asked_iss: 0,
    };
    let mut m = Scripted::new(b"").idling(LOOKS);
    assert_eq!(appliance::run(&dev, &mut m, &mut door), Ok(()));
    let t = m.transcript();
    assert!(t.contains("[infer] served 10.0.2.2:49152: "), "{t}");
    assert_eq!(door.asked_iss, 0, "a keyed listener numbers by cookie");
    let answer = String::from_utf8(peer.answer()).unwrap();
    assert!(
        answer.ends_with(&format!("digest {SERIAL_DIGEST}\n")),
        "{answer}"
    );
}

#[test]
fn a_model_that_asks_is_served_on_both_doors_with_the_same_tokens() {
    let dev = volume(&asking(
        &std::fs::read(MODEL).unwrap(),
        dialer::LISTEN_PORT as u32,
    ));
    let before = dev.snapshot();
    let mut door = PeerDoor::calling(NET_PROMPT);
    // The operator types a different prompt, then leaves the line idle while a peer calls.
    let mut m = Scripted::new(b"The big dog\n").idling(LOOKS);
    assert_eq!(appliance::run(&dev, &mut m, &mut door), Ok(()));
    let t = m.transcript();
    assert_eq!(door.opened, 1);

    assert!(
        t.contains("[infer] network proved: tcp 9, tcpconn 25, tcpnet 12, netguard 10 invariants"),
        "{t}"
    );
    assert!(
        t.contains("[infer] SERVING on 10.0.2.15:7777, one prompt per connection; sequence numbers keyed from a test"),
        "{t}"
    );
    assert!(t.contains("[infer] no authentication:"), "{t}");
    let ready = t.find("[infer] READY").unwrap();
    assert!(t.find("[infer] SERVING").unwrap() < ready, "{t}");
    // The serial door still answers, in the same boot.
    assert!(t.contains("infer> The big dog\n| "), "{t}");
    // The network door: who called and what it cost. Never what the peer sent.
    let served = format!(
        "[infer] served 10.0.2.2:49152: {} byte(s) asked, 5 prompt + 507 new tokens, stop ContextFull, ",
        NET_PROMPT.len()
    );
    assert!(t.contains(&served), "{t}");
    let line = t.lines().find(|l| l.starts_with("[infer] served")).unwrap();
    assert!(line.contains(" 0 B allocated, 0 clamps, digest "), "{line}");
    assert!(line.ends_with(SERIAL_DIGEST), "{line}");
    // The model may say those words itself, behind its mark; the machine's voice never does.
    assert!(
        t.lines()
            .all(|l| l.starts_with(MODEL_VOICE) || !l.contains("Once upon")),
        "the peer's text reached the serial line: {t}"
    );
    // Serving the peer, and every look at a quiet network after it, allocated nothing: on a
    // heap that never frees, a look that allocates is a machine that stops.
    let (first, last) = m.idle_heap.unwrap();
    assert_eq!(last - first, 0, "the looks at the network allocated");

    // What the peer received: the model behind its mark, then one machine line with the digest
    // the host computes for this prompt.
    let answer = String::from_utf8(door.link.answer()).unwrap();
    assert!(
        answer.starts_with("| , there was a little girl named Lily."),
        "{answer}"
    );
    assert!(
        answer.ends_with(&format!(
            "[infer] 5 prompt + 507 new tokens, stop ContextFull, digest {SERIAL_DIGEST}\n"
        )),
        "{answer}"
    );
    for l in answer.lines() {
        assert!(
            l.starts_with("| ") || l.starts_with("[infer] "),
            "unattributed {l:?}"
        );
    }
    assert!(dev.snapshot() == before);
}

#[test]
fn a_network_device_is_not_consent_and_a_key_that_is_not_a_port_opens_nothing() {
    let model = std::fs::read(MODEL).unwrap();
    let mut text = 4u64.to_le_bytes().to_vec();
    text.extend_from_slice(b"7777");
    let cases: [(Vec<u8>, Option<&str>); 3] = [
        (model.clone(), None),
        (
            with_metadata(&model, &serve_key(GGUF_STRING, &text), 1),
            Some("[infer] NETWORK REFUSED: the model's aletheia.serve.port is not a port (1..65535) - serial only"),
        ),
        (asking(&model, 0), Some("[infer] NETWORK REFUSED: the model's aletheia.serve.port is not a port")),
    ];
    for (file, refusal) in cases {
        let mut door = PeerDoor::calling(NET_PROMPT);
        let mut m = Scripted::new(b"Once upon a time\n").idling(LOOKS);
        assert_eq!(appliance::run(&volume(&file), &mut m, &mut door), Ok(()));
        let t = m.transcript();
        assert_eq!(door.opened, 0, "{t}");
        assert!(door.link.answered(b""), "{t}");
        assert!(
            !t.contains("SERVING") && !t.contains("network proved"),
            "{t}"
        );
        assert_eq!(t.contains("NETWORK"), refusal.is_some(), "{t}");
        if let Some(line) = refusal {
            assert!(t.contains(line), "{t}");
        }
        // The serial door answers all the same.
        assert!(t.contains(SERIAL_DIGEST), "{t}");
    }
}

#[test]
fn a_model_that_asks_on_a_machine_with_no_network_is_told_so_and_serves_its_serial_line() {
    let dev = volume(&asking(&std::fs::read(MODEL).unwrap(), 7777));
    let mut m = Scripted::new(b"Once upon a time\n").idling(LOOKS);
    assert_eq!(appliance::run(&dev, &mut m, &mut NoDoor), Ok(()));
    let t = m.transcript();
    assert!(
        t.contains("[infer] NETWORK REFUSED: this machine has no network device - serial only"),
        "{t}"
    );
    assert!(!t.contains("SERVING") && t.contains(SERIAL_DIGEST), "{t}");
}

#[test]
fn a_peer_that_sends_no_prompt_or_too_long_a_one_is_refused_by_name() {
    const NOTHING: &[u8] = b"\n";
    const TOO_LONG: &[u8] = &[b'x'; PROMPT_CAP + 40];
    for (question, name) in [(NOTHING, "EmptyPrompt"), (TOO_LONG, "PromptTooLong")] {
        let dev = volume(&asking(
            &std::fs::read(MODEL).unwrap(),
            dialer::LISTEN_PORT as u32,
        ));
        let mut door = PeerDoor::calling(question);
        let mut m = Scripted::new(b"").idling(LOOKS);
        assert_eq!(appliance::run(&dev, &mut m, &mut door), Ok(()));
        let t = m.transcript();
        assert!(t.contains(&format!("byte(s) asked, refused {name}")), "{t}");
        assert_eq!(
            String::from_utf8(door.link.answer()).unwrap(),
            format!("[infer] refused: {name}\n")
        );
    }
}
