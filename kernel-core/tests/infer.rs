//! Host proofs for the inference engine (ADR-273): the fixed-point functions against the
//! host's floating point, the GGUF reader against hostile files, and the engine against what
//! llama.cpp answers for a real model (`docs/evidence/infer001/`).

use kernel_core::appliance::{self, Door, Input, Machine, NoDoor, PROMPT};
use kernel_core::crypto::sha256;
use kernel_core::fixmath::{
    exp_neg_q30, f32_bits_to_fixed, fixed_to_f32_bits, isqrt_u64, sin_cos_q30, ONE_Q30,
};
use kernel_core::gguf::{self, ModelRefusal};
use kernel_core::infer::{Engine, Stop, PROMPT_CAP, W_FRAC};
use kernel_core::infersuite::{build_model, infer_suite, N_CTX, SEED};
use kernel_core::storage::{BlockDevice, MemBlockDevice, StorageError, BLOCK_SIZE};
use kernel_core::tcpnet::{dialer, ServerLink};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::panic::{catch_unwind, AssertUnwindSafe};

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

#[test]
fn greedy_generation_agrees_with_llama_cpp() {
    let mut e = engine();
    let lines = reference("gen");
    assert!(!lines.is_empty());
    let (mut agree, mut total, mut identical) = (0usize, 0usize, 0usize);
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
                    // A disagreement is only acceptable where llama.cpp itself could not
                    // tell the two tokens apart.
                    let margin = margins[i + 1 - prompt_tokens];
                    assert!(
                        margin <= NEAR_TIE_MILLI,
                        "{:?} position {}: engine {got}, llama.cpp {} by {margin} thousandths",
                        String::from_utf8_lossy(&prompt),
                        i + 1,
                        want[i + 1]
                    );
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
    println!(
        "top-1 agreement {agree}/{total}, identical continuations {identical}/{}, clamps {}",
        lines.len(),
        e.saturations
    );
    // Integer arithmetic has one answer, so these are exact on every host.
    assert_eq!((agree, total), TOP1_AGREEMENT);
    assert_eq!((identical, lines.len()), IDENTICAL_CONTINUATIONS);
    assert_eq!(e.saturations, 0);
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
    let n = infer_suite(&mut allocated, |_, passed, name| {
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
    let model = build_model(SEED);
    let header = gguf::parse(&model).unwrap().token_embd.off;
    let mut g = Gen(seed);
    let (mut refused, mut ran) = (0usize, 0usize);
    for case in 0..cases {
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
        let outcome = catch_unwind(AssertUnwindSafe(|| match Engine::load(hostile, N_CTX) {
            Ok(mut e) => {
                let _ = e.generate(b"ab cd z?", N_CTX, |_| {});
                let _ = e.encode(&[0xff; PROMPT_CAP]);
                true
            }
            Err(_) => false,
        }));
        match outcome {
            Ok(true) => ran += 1,
            Ok(false) => refused += 1,
            Err(payload) => {
                eprintln!(
                    "PROPERTY FAILURE campaign=infer seed=0x{seed:016x} case={case} cut={cut} edits={edits:?}"
                );
                std::panic::resume_unwind(payload);
            }
        }
    }
    println!("hostile models: {refused} refused, {ran} ran");
    assert!(refused > 0 && ran > 0);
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
        t.contains("[infer] network proved: tcp 9, tcpconn 25, tcpnet 6, netguard 10 invariants"),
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
