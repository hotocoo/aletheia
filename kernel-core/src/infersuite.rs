//! The inference engine's invariants, proved on every CPU at boot (ADR-273).
//!
//! A boot image does not carry a trained model — in the inference mode the model arrives on a
//! volume — so the suite BUILDS one: a complete GGUF file with a small vocabulary and weights
//! drawn from a fixed sequence. It is a fixture, not a language model; what it says is
//! meaningless and that is not the point. The point is that the reader, the tokenizer and the
//! arithmetic are the ones a real model goes through, and that the tokens it yields are the
//! same on aarch64, x86-64, RISC-V and the host, pinned here as one digest.

use alloc::vec::Vec;

use crate::crew::Crew;
use crate::crypto::Sha256;
use crate::fixmath::{
    exp_neg_q30, f32_bits_to_fixed, fixed_to_f32_bits, isqrt_u64, sin_cos_q30, HALF_PI_Q30,
    LN2_Q30, ONE_Q30,
};
use crate::ggmlquant::{decode_block, MAX_BLOCK};
use crate::gguf::{
    self, Encoding, ModelRefusal, DEFAULT_ALIGNMENT, ELEM_BYTES, ENCODINGS, MAGIC, T_ARRAY, T_F32,
    T_I32, T_STRING, T_U32, VERSION,
};
use crate::infer::{Engine, InferRefusal, Stop, PROMPT_CAP, W_FRAC};

/// The fixture's dimensions. The feed-forward width is chosen so that one row of its output
/// projection CAN exceed the accumulator budget when every weight is at the format's limit:
/// the overflow refusal needs a row that heavy to be provoked.
pub const N_EMBD: usize = 16;
pub const N_HEAD: usize = 4;
pub const N_HEAD_KV: usize = 2;
pub const N_FF: usize = 40;
pub const N_LAYER: usize = 2;
pub const N_CTX: usize = 32;

/// The fixture's vocabulary: text, score, GGUF token type. The merges are chosen so that the
/// tokenizer's order matters — `ab` and `cd` must join before `abcd` can.
pub const VOCAB: &[(&[u8], i32, i32)] = &[
    (b"<unk>", 0, 2),
    (b"<s>", 0, 3),
    (b"</s>", 0, 3),
    (b"\xe2\x96\x81", -1, 1),
    (b"a", -2, 1),
    (b"b", -3, 1),
    (b"c", -4, 1),
    (b"d", -5, 1),
    (b"ab", -6, 1),
    (b"\xe2\x96\x81a", -7, 1),
    (b"cd", -8, 1),
    (b"abcd", -9, 1),
    (b"\xe2\x96\x81ab", -10, 1),
    (b"<0x7A>", 0, 6),
    (b"e", -11, 1),
    (b".", -12, 1),
];
const BOS: u32 = 1;
const EOS: u32 = 2;

/// The seed the pinned digest was produced with.
pub const SEED: u32 = 0x4154_4c41;
/// Fractional bits of the fixture's weights: every weight is a multiple of 1/1024.
const FIXTURE_FRAC: u32 = 10;
/// Fixture weights lie in +/- this many 1024ths: a quarter.
const FIXTURE_SPREAD: u32 = 256;
/// Fixture gains lie this many 1024ths either side of one.
const FIXTURE_GAIN_SPREAD: u32 = 32;
/// The normalisation epsilon the fixture declares: 1e-5 as an IEEE-754 single.
const FIXTURE_EPS_BITS: u32 = 0x3727_c5ac;
/// Metadata keys the fixture writes.
const FIXTURE_KEYS: u64 = 14;
/// Tokens the determinism invariant generates.
const PINNED_TOKENS: usize = 24;
/// SHA-256 over the token ids the fixture yields for [`PINNED_PROMPT`]. One value for every
/// CPU: integer arithmetic has one answer.
const PINNED_PROMPT: &[u8] = b"ab cd";
/// The tokens that prompt becomes: the BOS, ` ab`, the space mark and `cd`.
const PINNED_PROMPT_TOKENS: usize = 4;
const PINNED_DIGEST: [u8; 32] = [
    0x74, 0xc6, 0x46, 0x47, 0xbb, 0x9e, 0xba, 0x26, 0xe4, 0x75, 0x34, 0x7e, 0x3f, 0xe5, 0x3b, 0x71,
    0xde, 0x32, 0x6c, 0x5d, 0x5f, 0x24, 0xe7, 0xa9, 0xc6, 0xb6, 0xb6, 0x5e, 0x5a, 0x35, 0x65, 0xf8,
];

/// Generations the allocation invariant measures across.
const ALLOCATION_RUNS: usize = 8;
/// Blocks of seeded bytes the decoding invariant feeds every encoding (ADR-280).
const DECODE_BLOCKS: usize = 16;
/// Room for one block of seeded bytes: at least the largest unit, `Q6_K`'s 210 bytes.
const DECODE_SRC: usize = 256;
/// SHA-256 over the singles every encoding decodes those bytes to, in [`ENCODINGS`] order. The
/// host computes it with the decoder `kernel-core/tests/ggmlquant.rs` holds to ggml's own
/// answers, so a CPU that agrees decodes as ggml does.
const DECODE_DIGEST: [u8; 32] = [
    0x7d, 0xfd, 0x7e, 0x6a, 0x53, 0x7a, 0xda, 0x15, 0x8c, 0xa2, 0x0e, 0x6a, 0xbe, 0x09, 0x88, 0x8a,
    0x2a, 0x43, 0xc9, 0x84, 0x74, 0xa3, 0x2f, 0x1f, 0x48, 0x2a, 0x3d, 0x3f, 0x2f, 0x0f, 0xe4, 0x3b,
];
/// Tolerance, in Q30 units, of the fixed-point functions against their known values.
const MATH_TOLERANCE: i64 = 64;

struct Writer(Vec<u8>);

impl Writer {
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn text(&mut self, s: &[u8]) {
        self.u64(s.len() as u64);
        self.0.extend_from_slice(s);
    }
    fn kv_u32(&mut self, key: &[u8], v: u32) {
        self.text(key);
        self.u32(T_U32);
        self.u32(v);
    }
    fn kv_text(&mut self, key: &[u8], v: &[u8]) {
        self.text(key);
        self.u32(T_STRING);
        self.text(v);
    }
    fn array(&mut self, key: &[u8], element: u32, n: usize) {
        self.text(key);
        self.u32(T_ARRAY);
        self.u32(element);
        self.u64(n as u64);
    }
}

struct Sequence(u32);

impl Sequence {
    /// xorshift32: a fixed sequence, not randomness.
    fn next(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        self.0
    }
}

/// How the fixture's matrices are written (ADR-279). Its gain vectors are always singles, as
/// llama.cpp's quantiser leaves them.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Stored {
    /// Singles drawn from the fixed sequence: the fixture the pinned digest is of.
    Singles,
    /// Halves or blocks drawn from the fixed sequence.
    As(Encoding),
    /// Singles holding exactly the values the same draws spell in that encoding: its twin.
    TwinOf(Encoding),
}

/// Bits of a half's mantissa, and the hidden bit above them.
const HALF_MANTISSA_BITS: u32 = 10;
const HALF_HIDDEN: u32 = 1 << HALF_MANTISSA_BITS;
const HALF_SIGN_SHIFT: u32 = 15;
/// The bit of a draw that gives a fixture half its sign.
const DRAW_SIGN_BIT: u32 = 1 << 16;
/// Fractional bits a fixture half is exact in. A half with exponent field `e` is
/// `(hidden + mantissa) * 2^(e - 25)`, so in this format it is `(hidden + mantissa) << (e - 1)`.
const TWIN_FRAC: u32 = 24;
const HALF_EXP_TO_TWIN_SHIFT: u32 = 1;
/// Largest and smallest value a `Q8_0` element takes, and how far a `Q4_0` one is biased.
const Q8_SPAN: u32 = 255;
const Q8_MAX: i32 = 127;
const Q4_VALUES: u32 = 16;
const Q4_BIAS: i32 = 8;
const NIBBLE_BITS: u32 = 4;

/// The exponent field of the halves a fixture stored as `enc` carries, chosen so that its
/// weights stay near the quarter the singles fixture spreads over: a half of 2^-3 as a weight,
/// 2^-10 as the scale of 127 steps, 2^-6 as the scale of 8.
fn fixture_half_exp(enc: Encoding) -> u32 {
    match enc {
        Encoding::F32 | Encoding::F16 => WEIGHT_HALF_EXP,
        Encoding::Q8_0 => Q8_SCALE_HALF_EXP,
        _ => Q4_SCALE_HALF_EXP,
    }
}

/// Elements of one `Q8_0` or `Q4_0` block, the blocks the fixture draws.
const BLOCK_ELEMS: usize = 32;
/// The encodings the fixture can draw its matrices in; any other is written as singles.
const FIXTURE_DRAWN: [Encoding; 3] = [Encoding::F16, Encoding::Q8_0, Encoding::Q4_0];

/// Exponent fields of the fixture's halves: 2^-3 for a weight (15 - 3), 2^-10 for the scale
/// of 127 steps, 2^-6 for the scale of 8.
const WEIGHT_HALF_EXP: u32 = 12;
const Q8_SCALE_HALF_EXP: u32 = 5;
const Q4_SCALE_HALF_EXP: u32 = 9;

/// One fixture half from one draw: its bit pattern, and its value in [`TWIN_FRAC`] bits,
/// computed from the draw and not from the bits.
fn fixture_half(draw: u32, exp: u32) -> (u16, i32) {
    let mantissa = draw % HALF_HIDDEN;
    let negative = draw & DRAW_SIGN_BIT != 0;
    let bits = ((negative as u32) << HALF_SIGN_SHIFT) | (exp << HALF_MANTISSA_BITS) | mantissa;
    let value = ((HALF_HIDDEN + mantissa) << (exp - HALF_EXP_TO_TWIN_SHIFT)) as i32;
    (bits as u16, if negative { -value } else { value })
}

/// Build the fixture: a complete GGUF file, as bytes.
pub fn build_model(seed: u32) -> Vec<u8> {
    build_stored(seed, Stored::Singles)
}

/// Build the fixture with its matrices written as `stored`.
pub fn build_stored(seed: u32, stored: Stored) -> Vec<u8> {
    let stored = match stored {
        Stored::As(e) | Stored::TwinOf(e) if !FIXTURE_DRAWN.contains(&e) => Stored::Singles,
        other => other,
    };
    // What a matrix is written as in the file, and what its values are drawn as.
    let (written, drawn) = match stored {
        Stored::Singles | Stored::As(Encoding::F32) | Stored::TwinOf(Encoding::F32) => {
            (Encoding::F32, None)
        }
        Stored::As(enc) => (enc, Some(enc)),
        Stored::TwinOf(enc) => (Encoding::F32, Some(enc)),
    };
    let kv_dim = N_HEAD_KV * (N_EMBD / N_HEAD);
    // (name suffix, rows, cols, is a gain vector)
    let layer_tensors: [(&[u8], usize, usize, bool); 9] = [
        (b"attn_q.weight", N_EMBD, N_EMBD, false),
        (b"attn_k.weight", kv_dim, N_EMBD, false),
        (b"attn_v.weight", kv_dim, N_EMBD, false),
        (b"attn_output.weight", N_EMBD, N_EMBD, false),
        (b"attn_norm.weight", 1, N_EMBD, true),
        (b"ffn_gate.weight", N_FF, N_EMBD, false),
        (b"ffn_down.weight", N_EMBD, N_FF, false),
        (b"ffn_up.weight", N_FF, N_EMBD, false),
        (b"ffn_norm.weight", 1, N_EMBD, true),
    ];
    let n_tensors = 3 + N_LAYER * layer_tensors.len();

    let mut w = Writer(Vec::new());
    w.0.extend_from_slice(MAGIC);
    w.u32(VERSION);
    w.u64(n_tensors as u64);
    w.u64(FIXTURE_KEYS);
    w.kv_text(b"general.architecture", b"llama");
    w.kv_text(b"tokenizer.ggml.model", b"llama");
    w.kv_u32(b"llama.context_length", N_CTX as u32);
    w.kv_u32(b"llama.embedding_length", N_EMBD as u32);
    w.kv_u32(b"llama.feed_forward_length", N_FF as u32);
    w.kv_u32(b"llama.attention.head_count", N_HEAD as u32);
    w.kv_u32(b"llama.attention.head_count_kv", N_HEAD_KV as u32);
    w.kv_u32(b"llama.block_count", N_LAYER as u32);
    w.text(b"llama.attention.layer_norm_rms_epsilon");
    w.u32(T_F32);
    w.u32(FIXTURE_EPS_BITS);
    w.kv_u32(b"tokenizer.ggml.bos_token_id", BOS);
    w.kv_u32(b"tokenizer.ggml.eos_token_id", EOS);
    w.array(b"tokenizer.ggml.tokens", T_STRING, VOCAB.len());
    for (text, _, _) in VOCAB {
        w.text(text);
    }
    w.array(b"tokenizer.ggml.scores", T_F32, VOCAB.len());
    for (_, score, _) in VOCAB {
        w.u32(fixed_to_f32_bits(*score, 0));
    }
    w.array(b"tokenizer.ggml.token_type", T_I32, VOCAB.len());
    for (_, _, kind) in VOCAB {
        w.u32(*kind as u32);
    }

    let mut offset = 0usize;
    let mut tensor = |w: &mut Writer, name: &[u8], rows: usize, cols: usize| {
        let enc = if rows == 1 { Encoding::F32 } else { written };
        w.text(name);
        if rows == 1 {
            w.u32(1);
            w.u64(cols as u64);
        } else {
            w.u32(2);
            w.u64(cols as u64);
            w.u64(rows as u64);
        }
        w.u32(enc.code());
        w.u64(offset as u64);
        offset = (offset + enc.bytes(rows * cols)).next_multiple_of(DEFAULT_ALIGNMENT);
    };
    tensor(&mut w, b"token_embd.weight", VOCAB.len(), N_EMBD);
    tensor(&mut w, b"output_norm.weight", 1, N_EMBD);
    tensor(&mut w, b"output.weight", VOCAB.len(), N_EMBD);
    for l in 0..N_LAYER {
        for (suffix, rows, cols, _) in layer_tensors {
            let mut name = Vec::new();
            name.extend_from_slice(b"blk.");
            name.push(b'0' + l as u8);
            name.push(b'.');
            name.extend_from_slice(suffix);
            tensor(&mut w, &name, rows, cols);
        }
    }

    let mut seq = Sequence(seed);
    let twin = written == Encoding::F32;
    let mut data =
        |w: &mut Writer, rows: usize, cols: usize, gain: bool| {
            w.0.resize(w.0.len().next_multiple_of(DEFAULT_ALIGNMENT), 0);
            if let Some(enc) = drawn.filter(|_| !gain) {
                let exp = fixture_half_exp(enc);
                if enc == Encoding::F16 {
                    for _ in 0..rows * cols {
                        let (bits, value) = fixture_half(seq.next(), exp);
                        if twin {
                            w.u32(fixed_to_f32_bits(value, TWIN_FRAC));
                        } else {
                            w.0.extend_from_slice(&bits.to_le_bytes());
                        }
                    }
                    return;
                }
                for _ in 0..rows * cols / BLOCK_ELEMS {
                    let (scale, unit) = fixture_half(seq.next(), exp);
                    let mut q = [0i32; BLOCK_ELEMS];
                    for step in q.iter_mut() {
                        *step = if enc == Encoding::Q8_0 {
                            (seq.next() % Q8_SPAN) as i32 - Q8_MAX
                        } else {
                            (seq.next() % Q4_VALUES) as i32 - Q4_BIAS
                        };
                    }
                    if twin {
                        for step in q {
                            w.u32(fixed_to_f32_bits(step * unit, TWIN_FRAC));
                        }
                        continue;
                    }
                    w.0.extend_from_slice(&scale.to_le_bytes());
                    if enc == Encoding::Q8_0 {
                        w.0.extend(q.iter().map(|&step| step as i8 as u8));
                    } else {
                        let (low, high) = q.split_at(BLOCK_ELEMS / 2);
                        w.0.extend(low.iter().zip(high).map(|(&l, &h)| {
                            ((l + Q4_BIAS) | ((h + Q4_BIAS) << NIBBLE_BITS)) as u8
                        }));
                    }
                }
                return;
            }
            for _ in 0..rows * cols {
                let v = if gain {
                    (1 << FIXTURE_FRAC) + (seq.next() % (2 * FIXTURE_GAIN_SPREAD + 1)) as i32
                        - FIXTURE_GAIN_SPREAD as i32
                } else {
                    (seq.next() % (2 * FIXTURE_SPREAD + 1)) as i32 - FIXTURE_SPREAD as i32
                };
                w.u32(fixed_to_f32_bits(v, FIXTURE_FRAC));
            }
        };
    data(&mut w, VOCAB.len(), N_EMBD, false);
    data(&mut w, 1, N_EMBD, true);
    data(&mut w, VOCAB.len(), N_EMBD, false);
    for _ in 0..N_LAYER {
        for (_, rows, cols, gain) in layer_tensors {
            data(&mut w, rows, cols, gain);
        }
    }
    w.0
}

/// Widths of the GGUF fields the suite steps over when it patches the fixture by name.
const U32_BYTES: usize = 4;
const U64_BYTES: usize = 8;
/// Where the container's version and its tensor count lie: straight after the magic.
const VERSION_AT: usize = MAGIC.len();
const TENSOR_COUNT_AT: usize = VERSION_AT + U32_BYTES;
/// GGUF's tensor type code for ggml's `Q8_K`: a format ggml only computes with and never reads
/// back as weights, so the engine refuses it (ADR-280).
const TENSOR_UNREAD: u32 = 15;

/// From the start of a text key to its value's bytes: the key, the type code, the length.
fn text_value_at(key_at: usize, key: &[u8]) -> usize {
    key_at + key.len() + U32_BYTES + U64_BYTES
}

/// From the start of a matrix's name to its type code: the name, the dimension count, two
/// dimensions. Its offset field follows the type code.
fn tensor_type_at(name_at: usize, name: &[u8]) -> usize {
    name_at + name.len() + U32_BYTES + 2 * U64_BYTES
}

/// From the start of a vector's name to its type code: the name, the dimension count, one
/// dimension.
fn vector_type_at(name_at: usize, name: &[u8]) -> usize {
    name_at + name.len() + U32_BYTES + U64_BYTES
}

/// The offset of `needle` in `hay`. The suite patches the fixture by name.
fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// The fixture with one byte range overwritten.
fn patched(model: &[u8], at: usize, bytes: &[u8]) -> Vec<u8> {
    let mut m = model.to_vec();
    m[at..at + bytes.len()].copy_from_slice(bytes);
    m
}

/// The inference engine's contract. `used_bytes` reports the CALLER's heap watermark, because
/// a claim about allocation has to be measured where the allocation happens.
pub fn infer_suite(
    crew: &'static Crew,
    used_bytes: &mut dyn FnMut() -> usize,
    mut report: impl FnMut(u32, bool, &'static str),
) -> Result<u32, (u32, &'static str)> {
    let mut n: u32 = 0;
    macro_rules! check {
        ($cond:expr, $name:expr) => {{
            n += 1;
            let passed = $cond;
            report(n, passed, $name);
            if !passed {
                return Err((n, $name));
            }
        }};
    }
    let near = |a: i64, b: i64| (a - b).abs() <= MATH_TOLERANCE;

    // 1 — exp(-x): exact at zero, a half at ln 2, known at one, zero far out, and never
    // rising as x grows. The softmax and the activation both stand on this function.
    {
        let e_inv = 395_007_542; // e^-1 in Q30
        let mut falling = true;
        let mut last = ONE_Q30;
        let mut x = 0;
        while x < 40 * ONE_Q30 {
            let e = exp_neg_q30(x);
            falling &= e <= last && e >= 0;
            last = e;
            x += ONE_Q30 / 7;
        }
        check!(
            exp_neg_q30(0) == ONE_Q30
                && near(exp_neg_q30(LN2_Q30), ONE_Q30 / 2)
                && near(exp_neg_q30(ONE_Q30), e_inv)
                && exp_neg_q30(i64::MAX) == 0
                && falling,
            "infer: exp is exact at zero, known at one and ln 2, and never rises"
        );
    }

    // 2 — sine and cosine: known at the quadrant corners and at pi/6, and on the unit circle
    // everywhere between. A rotation that leaves the circle changes a vector's length.
    {
        let (s0, c0) = sin_cos_q30(0);
        let (s1, c1) = sin_cos_q30(HALF_PI_Q30);
        let (s6, _) = sin_cos_q30(HALF_PI_Q30 / 3);
        let (s3, c3) = sin_cos_q30(3 * HALF_PI_Q30 + HALF_PI_Q30 / 3);
        let mut on_circle = true;
        let mut a = 0;
        while a < 9 * HALF_PI_Q30 {
            let (s, c) = sin_cos_q30(a);
            on_circle &= near((s * s + c * c) >> 30, ONE_Q30);
            a += HALF_PI_Q30 / 11;
        }
        check!(
            s0 == 0
                && c0 == ONE_Q30
                && near(s1, ONE_Q30)
                && near(c1, 0)
                && near(s6, ONE_Q30 / 2)
                && near(c3, ONE_Q30 / 2)
                && s3 < 0
                && on_circle,
            "infer: sine and cosine are known at the corners and stay on the unit circle"
        );
    }

    // 3 — the integer square root is the floor, at the edges of the type too.
    {
        let mut floor = true;
        let mut v = 1u64;
        while v < u64::MAX / 3 {
            let r = isqrt_u64(v);
            floor &= r * r <= v && (r + 1) * (r + 1) > v;
            v = v * 3 + 1;
        }
        check!(
            isqrt_u64(0) == 0
                && isqrt_u64(1) == 1
                && isqrt_u64(u64::MAX) == u32::MAX as u64
                && isqrt_u64(1 << 62) == 1 << 31
                && floor,
            "infer: the integer square root is the floor over the whole range"
        );
    }

    // 4 — a weight is read from its IEEE-754 bits without a floating-point instruction, and
    // an infinity or a NaN is refused, not approximated.
    {
        let one = 0x3f80_0000;
        let minus_half = 0xbf00_0000;
        let infinity = 0x7f80_0000;
        let nan = 0x7fc0_0000;
        let subnormal = 0x0000_0001;
        let mut round_trip = true;
        let mut v = -(1 << 22);
        while v < 1 << 22 {
            round_trip &= f32_bits_to_fixed(fixed_to_f32_bits(v, W_FRAC), W_FRAC) == Some(v as i64);
            v += 4097;
        }
        check!(
            f32_bits_to_fixed(one, W_FRAC) == Some(1 << W_FRAC)
                && f32_bits_to_fixed(minus_half, W_FRAC) == Some(-(1 << (W_FRAC - 1)))
                && f32_bits_to_fixed(one, 0) == Some(1)
                && f32_bits_to_fixed(infinity, W_FRAC).is_none()
                && f32_bits_to_fixed(nan, W_FRAC).is_none()
                && f32_bits_to_fixed(subnormal, W_FRAC) == Some(0)
                && f32_bits_to_fixed(0x8000_0000, W_FRAC) == Some(0)
                && round_trip,
            "infer: a weight is read from its bits exactly and a non-finite one is refused"
        );
    }

    let model = build_model(SEED);
    // The first tensor starts where the header and its padding end.
    let header_end = gguf::parse(&model).map_or(0, |m| m.token_embd.off);

    // 5 — the reader finds the model the file describes.
    {
        let ok = gguf::parse(&model).is_ok_and(|m| {
            m.n_embd == N_EMBD
                && m.n_ff == N_FF
                && m.n_head == N_HEAD
                && m.n_head_kv == N_HEAD_KV
                && m.n_layer == N_LAYER
                && m.n_ctx == N_CTX
                && m.head_dim == N_EMBD / N_HEAD
                && m.vocab() == VOCAB.len()
                && m.bos == BOS
                && m.eos == EOS
                && m.weights.len() == 3 + 9 * N_LAYER
                && m.weights.iter().all(|s| s.off + s.bytes() <= model.len())
        });
        check!(ok, "infer: the reader finds the model the file describes");
    }

    // 6 — a file cut short ANYWHERE is refused. Every prefix of the header, and the file one
    // byte short of its last tensor: a reader that trusted one length would walk off the end.
    {
        let mut refused = header_end > 0;
        for len in 0..header_end.min(model.len()) {
            refused &= gguf::parse(&model[..len]).is_err();
        }
        refused &= gguf::parse(&model[..model.len() - 1]).err() == Some(ModelRefusal::TensorBounds);
        check!(
            refused,
            "infer: a model cut short at any byte of its header is refused"
        );
    }

    // 7 — what the reader does not speak it refuses BY NAME: another container, another
    // version, another architecture, a tensor type it cannot compute with, a tensor it does
    // not know, and a count no file could hold.
    {
        let arch_key = b"general.architecture";
        let arch = find(&model, arch_key).map_or(0, |at| text_value_at(at, arch_key));
        let q_name = b"blk.0.attn_q.weight";
        let q = find(&model, q_name).unwrap_or(0);
        let q_type = tensor_type_at(q, q_name);
        let wrong_magic = gguf::parse(&patched(&model, 0, b"GGUG")).err();
        let wrong_version =
            gguf::parse(&patched(&model, VERSION_AT, &(VERSION - 1).to_le_bytes())).err();
        let wrong_arch = gguf::parse(&patched(&model, arch, b"gpt2x")).err();
        let wrong_type = gguf::parse(&patched(&model, q_type, &TENSOR_UNREAD.to_le_bytes())).err();
        // A gain vector of sixteen elements is half a block.
        let gain_name = b"blk.0.attn_norm.weight";
        let gain = find(&model, gain_name).unwrap_or(0);
        let gain_type = vector_type_at(gain, gain_name);
        let half_block = gguf::parse(&patched(
            &model,
            gain_type,
            &Encoding::Q8_0.code().to_le_bytes(),
        ))
        .err();
        let unknown = gguf::parse(&patched(&model, q, b"blk.0.attn_b.weight")).err();
        let duplicate = gguf::parse(&patched(&model, q, b"blk.0.attn_k.weight")).err();
        let too_many =
            gguf::parse(&patched(&model, TENSOR_COUNT_AT, &u64::MAX.to_le_bytes())).err();
        check!(
            arch > 0
                && q > 0
                && wrong_magic == Some(ModelRefusal::Magic)
                && wrong_version == Some(ModelRefusal::Version)
                && wrong_arch == Some(ModelRefusal::Architecture)
                && wrong_type == Some(ModelRefusal::TensorType)
                && gain > 0
                && half_block == Some(ModelRefusal::TensorBlocks)
                && unknown == Some(ModelRefusal::UnknownTensor)
                && duplicate == Some(ModelRefusal::DuplicateTensor)
                && too_many == Some(ModelRefusal::TooMany),
            "infer: a foreign container, version, architecture or tensor is refused by name"
        );
    }

    // 8 — a tensor may not lie outside the file, off its alignment, or over another. The
    // weights are converted in place, so an overlap would be converted twice.
    {
        let k_name = b"blk.0.attn_k.weight";
        // The offset field follows the type code.
        let k = find(&model, k_name).map_or(0, |at| tensor_type_at(at, k_name) + U32_BYTES);
        let outside = gguf::parse(&patched(&model, k, &(1u64 << 40).to_le_bytes())).err();
        let unaligned = gguf::parse(&patched(&model, k, &4u64.to_le_bytes())).err();
        let overlapping = gguf::parse(&patched(&model, k, &0u64.to_le_bytes())).err();
        check!(
            k > 0
                && outside == Some(ModelRefusal::TensorBounds)
                && unaligned == Some(ModelRefusal::TensorBounds)
                && overlapping == Some(ModelRefusal::TensorOrder),
            "infer: a tensor outside the file, off its alignment or over another is refused"
        );
    }

    // 9 — the weights themselves are checked while they are converted: a non-finite one, one
    // too large for the format, and a row heavy enough to overflow the accumulator. The last
    // is the proof that the arithmetic cannot wrap, made per model, at load.
    {
        let spans = gguf::parse(&model).map(|m| (m.layers[0].attn_q, m.layers[0].ffn_down));
        let (q, down) = spans.unwrap_or_default();
        let infinity = 0x7f80_0000u32.to_le_bytes();
        // 4096.0: past the 2048.0 a Q20 weight can hold.
        let huge = fixed_to_f32_bits(4096, 0).to_le_bytes();
        // 2000.0 in every column of one row: within the format, 80000 across the row.
        let mut heavy = model.clone();
        for c in heavy[down.off..down.off + down.cols * ELEM_BYTES]
            .as_chunks_mut::<ELEM_BYTES>()
            .0
        {
            *c = fixed_to_f32_bits(2000, 0).to_le_bytes();
        }
        let non_finite = Engine::load(patched(&model, q.off, &infinity), N_CTX).err();
        let out_of_domain = Engine::load(patched(&model, q.off, &huge), N_CTX).err();
        let overflow = Engine::load(heavy, N_CTX).err();
        check!(
            q.cols == N_EMBD
                && non_finite == Some(ModelRefusal::NonFinite)
                && out_of_domain == Some(ModelRefusal::WeightOutOfDomain)
                && overflow == Some(ModelRefusal::AccumulatorOverflow),
            "infer: a non-finite, oversized or accumulator-overflowing weight is refused at load"
        );
    }

    // 10 — a model stored as halves or in blocks (ADR-279) is the model its values spell: it
    // loads to the same weights, bit for bit, as singles holding those values, and so yields
    // the same tokens. The twin's values come from the draws, not from the decoder.
    {
        let mut same = true;
        for enc in [Encoding::F16, Encoding::Q8_0, Encoding::Q4_0] {
            let stored = build_stored(SEED, Stored::As(enc));
            let read_as = gguf::parse(&stored)
                .is_ok_and(|m| m.layers[0].attn_q.enc == enc && m.decoded_bytes() > 0);
            let run = |file: Vec<u8>| {
                let mut engine = Engine::load(file, N_CTX).ok()?;
                let said = engine.generate(PINNED_PROMPT, PINNED_TOKENS, |_| {}).ok()?;
                Some((engine.weights_digest(), said))
            };
            let (a, b) = (run(stored), run(build_stored(SEED, Stored::TwinOf(enc))));
            same &= read_as && a.is_some() && a == b;
        }
        check!(
            same,
            "infer: a model stored as halves or in blocks is the singles its values spell"
        );
    }

    let Ok(mut engine) = Engine::load(model, N_CTX) else {
        check!(false, "infer: the fixture loads");
        return Ok(n);
    };

    // 11 — the tokenizer merges by score, leftmost first, and falls back to a byte token and
    // then to the unknown token for what the vocabulary cannot spell.
    {
        let spaced = engine
            .encode(b"ab cd z?")
            .map(|ids| ids == [1, 12, 3, 10, 3, 13, 0]);
        let ordered = engine.encode(b"abcd").map(|ids| ids == [1, 3, 11]);
        let empty = engine.encode(b"").map(|ids| ids == [1]);
        let too_long = engine.encode(&[b'a'; PROMPT_CAP + 1]).err();
        check!(
            spaced == Ok(true)
                && ordered == Ok(true)
                && empty == Ok(true)
                && too_long == Some(InferRefusal::PromptTooLong),
            "infer: the tokenizer merges by score and falls back to bytes, then to unknown"
        );
    }

    // 12 — a token prints as its text with the space restored, a byte token as its byte, and
    // a control token as nothing: the model's end-of-text never reaches the operator.
    {
        let mut out = [0u8; gguf::MAX_TOKEN_LEN];
        let word = engine.piece(12, &mut out);
        let word_ok = &out[..word] == b" ab";
        let byte = engine.piece(13, &mut out);
        let byte_ok = &out[..byte] == b"z";
        check!(
            word_ok
                && byte_ok
                && engine.piece(BOS, &mut out) == 0
                && engine.piece(EOS, &mut out) == 0
                && engine.piece(VOCAB.len() as u32, &mut out) == 0,
            "infer: a token prints as text, a byte token as its byte, a control token as nothing"
        );
    }

    // 13 — the same prompt yields the same tokens, here and on every other CPU: the digest is
    // one constant for all of them.
    let first = engine.generate(PINNED_PROMPT, PINNED_TOKENS, |_| {});
    {
        let again = engine.generate(PINNED_PROMPT, PINNED_TOKENS, |_| {});
        check!(
            first.is_ok()
                && first == again
                && first.is_ok_and(
                    |g| g.digest == PINNED_DIGEST && g.prompt_tokens == PINNED_PROMPT_TOKENS
                ),
            "infer: the same prompt yields the pinned tokens, twice, on every CPU"
        );
    }

    // 14 — generating allocates NOTHING: everything was reserved when the model loaded.
    {
        let before = used_bytes();
        let mut ok = true;
        for _ in 0..ALLOCATION_RUNS {
            ok &= engine
                .generate(PINNED_PROMPT, PINNED_TOKENS, |_| {})
                .is_ok();
        }
        let after = used_bytes();
        check!(
            ok && before == after,
            "infer: generating tokens allocates nothing"
        );
    }

    // 15 — the context is a hard bound: a generation that reaches it stops and says so, and
    // a token placed past it or outside the vocabulary is refused by name.
    {
        let full = engine.generate(PINNED_PROMPT, usize::MAX, |_| {});
        let stopped = full.is_ok_and(|g| {
            matches!(g.stop, Stop::ContextFull | Stop::EndOfText)
                && g.prompt_tokens + g.new_tokens <= N_CTX
        });
        engine.reset();
        let mut placed = 0;
        while engine.advance(BOS).is_ok() {
            placed += 1;
        }
        let past = engine.advance(BOS).err();
        engine.reset();
        let bad = engine.advance(VOCAB.len() as u32).err();
        check!(
            stopped
                && placed == N_CTX
                && past == Some(InferRefusal::ContextFull)
                && bad == Some(InferRefusal::BadToken),
            "infer: the context is a hard bound and a token past it is refused by name"
        );
    }

    // 16 — every encoding llama.cpp writes (ADR-280) decodes the same seeded bytes to the
    // singles the host pinned: one digest on every CPU, NaN and subnormal included.
    {
        let mut seq = Sequence(SEED);
        let mut sha = Sha256::new();
        let mut src = [0u8; DECODE_SRC];
        let mut out = [0u32; MAX_BLOCK];
        let mut fits = true;
        for &(enc, _, unit_elems, unit_bytes) in ENCODINGS.iter() {
            let Some(src) = src.get_mut(..unit_bytes) else {
                fits = false;
                break;
            };
            for _ in 0..DECODE_BLOCKS {
                for word in src.chunks_mut(U32_BYTES) {
                    word.copy_from_slice(&seq.next().to_le_bytes()[..word.len()]);
                }
                decode_block(enc, src, &mut out[..unit_elems]);
                for single in &out[..unit_elems] {
                    sha.update(&single.to_le_bytes());
                }
            }
        }
        check!(
            fits && sha.finalize() == DECODE_DIGEST,
            "infer: every encoding llama.cpp writes decodes to the pinned singles on every CPU"
        );
    }

    // 17 — a model computed on its blocks (ADR-281) is the model decoded: the same weights, the
    // same tokens, and generating allocates nothing, with rows that start inside a block. `Q8_0`
    // and `Q4_0` rows are computed on their blocks' integers (ADR-282).
    {
        let mut same = true;
        for enc in FIXTURE_DRAWN {
            let file = build_stored(SEED, Stored::As(enc));
            let (Ok(mut decoded), Ok(mut blocks)) = (
                Engine::load(file.clone(), N_CTX),
                Engine::load_on_blocks(file, N_CTX),
            ) else {
                same = false;
                break;
            };
            let want = decoded.generate(PINNED_PROMPT, PINNED_TOKENS, |_| {});
            let before = used_bytes();
            let got = blocks.generate(PINNED_PROMPT, PINNED_TOKENS, |_| {});
            same &= used_bytes() == before
                && blocks.on_blocks()
                && !decoded.on_blocks()
                && want.is_ok()
                && got == want
                && blocks.weights_digest() == decoded.weights_digest();
        }
        check!(
            same,
            "infer: a model computed on its blocks is the model decoded, allocating nothing"
        );
    }

    // 18 — every processor the machine started works on one model (ADR-283): they stand in one
    // job at the same moment, and a model whose every product is cut between them gives the
    // tokens and the clamps one processor gives, allocating nothing.
    {
        let mut same = crew.muster();
        for enc in FIXTURE_DRAWN {
            let file = build_stored(SEED, Stored::As(enc));
            let (Ok(mut alone), Ok(mut shared)) = (
                Engine::load_on_blocks(file.clone(), N_CTX),
                Engine::load_on_blocks(file, N_CTX),
            ) else {
                same = false;
                break;
            };
            shared.employ(crew, 1);
            let want = alone.generate(PINNED_PROMPT, PINNED_TOKENS, |_| {});
            let before = used_bytes();
            let got = shared.generate(PINNED_PROMPT, PINNED_TOKENS, |_| {});
            same &= used_bytes() == before
                && want.is_ok()
                && got == want
                && shared.saturations == alone.saturations;
        }
        check!(
            same,
            "infer: a model computed by every processor is the model computed by one"
        );
    }

    Ok(n)
}
