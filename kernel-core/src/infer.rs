//! The inference engine: a llama-architecture transformer in integer arithmetic (ADR-273).
//!
//! This is what the machine runs when it boots as an inference engine instead of as an
//! operating system: a GGUF model goes in, a prompt goes in, tokens come out, and there is no
//! process, file system or shell in between. The engine is `no_std`, allocates everything it
//! will ever use while the model loads, and computes in fixed point, for three reasons that
//! are all the same reason — the kernels have no floating point (`fixmath`):
//!
//! * the same prompt yields the same tokens on aarch64, x86-64, RISC-V and the host, bit for
//!   bit, which is pinned by a digest in the gates;
//! * generating a token allocates nothing, which is measured;
//! * no accumulator can overflow, which is PROVED per model while it loads: every matrix
//!   row's absolute sum is checked against the budget the activation range leaves, and a
//!   model that fails is refused by name.
//!
//! Formats. Activations are Q16 in an `i32`, clamped to +/-1024 with every clamp counted.
//! Weights are Q20 in an `i32`, converted in place from the file's IEEE-754 singles, so the
//! model occupies the bytes it arrived in. Attention scores and probabilities are Q30 and Q24.
//!
//! Matrix products are cut by rows, and attention by heads, across a [`Crew`] when the machine has
//! one (ADR-283): a row and a head each depend on no other, so who computes one changes nothing.
//!
//! Scope, stated: greedy decoding only, one sequence, scalar arithmetic. Agreement with
//! llama.cpp's floating-point answer is measured, not assumed (`tests/infer.rs`).

use alloc::vec::Vec;

use crate::crew::{Crew, MAX_PARTS};
use crate::crypto::Sha256;
use crate::fixmath::{
    exp_neg_q30, f32_bits_order_key, f32_bits_to_fixed, isqrt_u64, scaled_magnitude, sin_cos_q30,
    ONE_Q30, Q30,
};
use crate::ggmlquant::{self, MAX_BLOCK, SCALED_BLOCK};
use crate::gguf::{self, try_vec, Encoding, Model, ModelRefusal, Span, ELEM_BYTES, MAX_TOKEN_LEN};
use crate::sync::SpinLock;

/// Fractional bits of an activation.
pub const X_FRAC: u32 = 16;
/// Largest activation magnitude, raw: 1024.0. Every activation is clamped here, so every
/// bound below can assume it.
pub const X_LIMIT: i64 = 1 << 26;
/// Fractional bits of a weight.
pub const W_FRAC: u32 = 20;
/// Fractional bits of an attention probability.
const P_FRAC: u32 = 24;
/// Largest absolute row sum of a weight matrix, raw: 65536.0. A row at this budget times an
/// activation at [`X_LIMIT`] is 2^62, inside an `i64`.
pub const ACC_L1_BUDGET: i64 = 1 << 36;
/// Squares are shifted right this far before they are summed, so that [`gguf::MAX_EMBD`] of
/// them at [`X_LIMIT`] still fit: 2^48 each, 2^61 together.
const RMS_SHIFT: u32 = 4;
/// Fractional bits of the mean square that results.
const RMS_FRAC: u32 = 2 * X_FRAC - RMS_SHIFT;
/// The mean square is shifted left this far before its root is taken. 2^48 becomes 2^62.
const RMS_ROOT_SHIFT: u32 = 14;
/// Fractional bits of the root that results.
const RMS_ROOT_FRAC: u32 = (RMS_FRAC + RMS_ROOT_SHIFT) / 2;
/// Activation times gain is Q36; divided by the root it must come out Q16.
const NORM_SHIFT: u32 = RMS_ROOT_FRAC - W_FRAC;
/// Largest normalisation epsilon accepted, in [`RMS_FRAC`]: 1.0. Keeps the root's argument
/// inside the bound above.
const EPS_LIMIT: i64 = 1 << RMS_FRAC;
/// ln 10000 in Q30: the RoPE frequency base the tables are built for
/// ([`gguf::ROPE_FREQ_BASE_BITS`]).
const LN_ROPE_BASE_Q30: i64 = 9_889_527_671;
/// Longest prompt accepted, in bytes.
pub const PROMPT_CAP: usize = 256;
/// A prompt's bytes after whitespace is escaped: each space becomes a three-byte mark, plus
/// the mark the tokenizer prefixes.
const ESCAPED_CAP: usize = ESCAPED_SPACE.len() * (PROMPT_CAP + 1);
/// SentencePiece writes a space as U+2581.
const ESCAPED_SPACE: [u8; 3] = [0xe2, 0x96, 0x81];
/// RoPE rotates an activation two elements at a time.
const ROPE_PAIR: usize = 2;
/// `pair` entry for two neighbours whose concatenation is not a token.
const NO_TOKEN: u32 = u32::MAX;
/// GGUF token types the engine prints.
const TOKEN_NORMAL: i32 = 1;
const TOKEN_USER_DEFINED: i32 = 4;
const TOKEN_BYTE: i32 = 6;
/// The length of a byte token's text, `<0xNN>`.
const BYTE_TOKEN_LEN: usize = 6;
const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";
/// Bytes a UTF-8 sequence occupies, by the high nibble of its first byte — the table
/// llama.cpp splits a prompt with. A continuation byte met first is a sequence of one.
const UTF8_LEN: [u8; 16] = [1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 2, 2, 3, 4];

/// Why the engine refused to go on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InferRefusal {
    /// The prompt is longer than [`PROMPT_CAP`] bytes.
    PromptTooLong,
    /// The context is full: there is no position left to place a token at.
    ContextFull,
    /// A token id outside the vocabulary.
    BadToken,
    /// A prompt with nothing in it, from a peer on the network. The serial line treats an empty
    /// line as nothing typed; a peer that sends nothing does not get the processor.
    EmptyPrompt,
}

impl InferRefusal {
    pub fn name(self) -> &'static str {
        match self {
            InferRefusal::PromptTooLong => "PromptTooLong",
            InferRefusal::ContextFull => "ContextFull",
            InferRefusal::BadToken => "BadToken",
            InferRefusal::EmptyPrompt => "EmptyPrompt",
        }
    }
}

/// Why a generation ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// The model produced its end-of-text token.
    EndOfText,
    /// The caller's token limit was reached.
    Limit,
    /// The context filled.
    ContextFull,
}

impl Stop {
    pub fn name(self) -> &'static str {
        match self {
            Stop::EndOfText => "EndOfText",
            Stop::Limit => "Limit",
            Stop::ContextFull => "ContextFull",
        }
    }
}

/// What one generation did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Generated {
    pub prompt_tokens: usize,
    pub new_tokens: usize,
    pub stop: Stop,
    /// SHA-256 over every token id, prompt and generated, as little-endian 32-bit words. Two
    /// machines that agree on this agree on every token.
    pub digest: [u8; 32],
}

/// A loaded model and everything needed to run it.
pub struct Engine {
    buf: Vec<u8>,
    m: Model,
    ctx: usize,
    pos: usize,
    eps: i64,
    inv_sqrt_head: i64,
    theta: Vec<i64>,
    sin: Vec<i64>,
    cos: Vec<i64>,
    x: Vec<i32>,
    xn: Vec<i32>,
    r: Vec<i32>,
    q: Vec<i32>,
    cat: Vec<i32>,
    gate: Vec<i32>,
    up: Vec<i32>,
    /// Whether matrices are computed on their blocks rather than on a decoded copy.
    on_blocks: bool,
    team: Team,
    kcache: Vec<i32>,
    vcache: Vec<i32>,
    /// Attention scores over the context, and one head's accumulator, for each part the heads
    /// may be cut into.
    score: Vec<i64>,
    hacc: Vec<i64>,
    sorted: Vec<u32>,
    esc: Vec<u8>,
    sym: Vec<(u16, u16)>,
    pair: Vec<u32>,
    ids: Vec<u32>,
    /// Activations that reached [`X_LIMIT`] and were clamped. Zero on a model the fixed-point
    /// range fits; anything else says the answer has drifted from the trained one.
    pub saturations: u64,
}

fn zeroed<T: Clone + Default>(n: usize) -> Result<Vec<T>, ModelRefusal> {
    let mut v = try_vec(n)?;
    v.resize(n, T::default());
    Ok(v)
}

fn word(c: &[u8; ELEM_BYTES]) -> u32 {
    u32::from_le_bytes(*c)
}

/// The 32-bit word at byte `at` of `buf`.
fn word_at(buf: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([buf[at], buf[at + 1], buf[at + 2], buf[at + 3]])
}

fn weight(c: &[u8; ELEM_BYTES]) -> i64 {
    word(c) as i32 as i64
}

fn tensor(buf: &[u8], span: Span) -> (&[u8], usize) {
    (&buf[span.off..span.off + span.bytes()], span.cols)
}

fn clamp_x(v: i64, saturations: &mut u64) -> i32 {
    if v > X_LIMIT {
        *saturations += 1;
        X_LIMIT as i32
    } else if v < -X_LIMIT {
        *saturations += 1;
        -X_LIMIT as i32
    } else {
        v as i32
    }
}

/// Store one weight as Q20 in its four bytes and add it to its row's weight: a value that is
/// not finite or does not fit the format is refused here, whatever it was decoded from.
fn seal(cell: &mut [u8; ELEM_BYTES], v: Option<i64>, l1: &mut i64) -> Result<(), ModelRefusal> {
    *cell = proved(v, l1)?.to_le_bytes();
    Ok(())
}

/// One weight in Q20, refused if not finite or out of range, added to its row's weight.
fn proved(v: Option<i64>, l1: &mut i64) -> Result<i32, ModelRefusal> {
    let w = i32::try_from(v.ok_or(ModelRefusal::NonFinite)?)
        .map_err(|_| ModelRefusal::WeightOutOfDomain)?;
    *l1 += (w as i64).abs();
    Ok(w)
}

/// A single the load already proved, in Q20.
fn q20(bits: u32) -> i32 {
    f32_bits_to_fixed(bits, W_FRAC).unwrap_or(0) as i32
}

/// A row may not be heavy enough to overflow the accumulator of the product it is used in.
fn light(l1: i64) -> Result<(), ModelRefusal> {
    if l1 > ACC_L1_BUDGET {
        return Err(ModelRefusal::AccumulatorOverflow);
    }
    Ok(())
}

/// Rewrite one tensor from IEEE-754 singles to Q20 in place, proving on the way that no row
/// can overflow the accumulator of the product it will be used in.
fn convert(buf: &mut [u8], span: Span) -> Result<(), ModelRefusal> {
    for row in buf[span.off..span.off + span.bytes()].chunks_exact_mut(span.cols * ELEM_BYTES) {
        let mut l1 = 0i64;
        for c in row.as_chunks_mut::<ELEM_BYTES>().0 {
            let v = f32_bits_to_fixed(word(c), W_FRAC);
            seal(c, v, &mut l1)?;
        }
        light(l1)?;
    }
    Ok(())
}

/// Decode a tensor that is not stored as singles from `src`, its bytes in the file, handing
/// each weight in Q20 to `put` in order (ADR-279, ADR-280), block by block, under the proof
/// [`convert`] makes for a tensor of singles. Each block becomes singles exactly as ggml
/// dequantises it ([`ggmlquant`]), and each single becomes Q20 as one read from the file
/// would. A matrix computed on its blocks (ADR-281) is proved here and stored nowhere.
fn decode(src: &[u8], span: Span, mut put: impl FnMut(i32)) -> Result<(), ModelRefusal> {
    let (unit_elems, unit_bytes) = span.enc.unit();
    let mut singles = [0u32; MAX_BLOCK];
    let (mut l1, mut col) = (0i64, 0usize);
    for block in src.chunks_exact(unit_bytes) {
        let singles = &mut singles[..unit_elems];
        ggmlquant::decode_block(span.enc, block, singles);
        for &bits in singles.iter() {
            put(proved(f32_bits_to_fixed(bits, W_FRAC), &mut l1)?);
            col += 1;
            if col == span.cols {
                light(l1)?;
                (l1, col) = (0, 0);
            }
        }
    }
    Ok(())
}

/// Row `r` of `span` in Q20, element by element into `each`. A tensor kept in its blocks (ADR-281)
/// is decoded from the blocks the row's elements lie in; the row may start inside a block.
fn row_q20(buf: &[u8], span: Span, r: usize, mut each: impl FnMut(usize, i32)) {
    let cols = span.cols;
    if span.enc == Encoding::F32 {
        let at = span.off + r * cols * ELEM_BYTES;
        let row = buf[at..at + cols * ELEM_BYTES].as_chunks::<ELEM_BYTES>().0;
        for (i, c) in row.iter().enumerate() {
            each(i, word(c) as i32);
        }
        return;
    }
    let (unit_elems, unit_bytes) = span.enc.unit();
    let mut singles = [0u32; MAX_BLOCK];
    let first = r * cols;
    let (mut block, mut done) = (first / unit_elems, 0);
    while done < cols {
        let at = span.off + block * unit_bytes;
        let singles = &mut singles[..unit_elems];
        ggmlquant::decode_block(span.enc, &buf[at..at + unit_bytes], singles);
        let skip = first + done - block * unit_elems;
        for &bits in singles[skip..].iter().take(cols - done) {
            each(done, q20(bits));
            done += 1;
        }
        block += 1;
    }
}

/// Row `r` of `span` times `x`, in Q20 x Q16.
fn dot(buf: &[u8], span: Span, r: usize, x: &[i32]) -> i64 {
    if span.enc == Encoding::F32 {
        let at = span.off + r * span.cols * ELEM_BYTES;
        return buf[at..at + span.cols * ELEM_BYTES]
            .as_chunks::<ELEM_BYTES>()
            .0
            .iter()
            .zip(x)
            .map(|(c, &v)| weight(c) * v as i64)
            .sum();
    }
    if let Some(sum) = dot_scaled(buf, span, r, x) {
        return sum;
    }
    let mut sum = 0i64;
    row_q20(buf, span, r, |i, w| sum += w as i64 * x[i] as i64);
    sum
}

/// Row `r` of a `Q4_0` or `Q8_0` matrix kept in its blocks times `x`, computed on the blocks'
/// integers (ADR-282); `None` for any other encoding. Weight `j` of a block is the Q20 rounding
/// of `k[j] * m * 2^e`. When the scale's quantum is no finer than Q20's (`e + W_FRAC >= 0`)
/// that is `k[j]` times the scale in Q20, so the block's sum is one product, exactly; otherwise
/// each weight is rounded as its single would be. The sum is the one [`row_q20`] gives: same
/// weights, exact integer sums, so grouping changes nothing. It cannot overflow where that one
/// does not:
/// `|scale * sum(k x)| <= sum(|w x|)`, which the row's proved weight bounds.
fn dot_scaled(buf: &[u8], span: Span, r: usize, x: &[i32]) -> Option<i64> {
    let (unit_elems, unit_bytes) = span.enc.unit();
    let mut k = [0i8; SCALED_BLOCK];
    let first = r * span.cols;
    let (mut sum, mut done) = (0i64, 0);
    while done < span.cols {
        let block = (first + done) / unit_elems;
        let skip = first + done - block * unit_elems;
        let at = span.off + block * unit_bytes;
        let (m, e) = ggmlquant::scaled_ints(span.enc, &buf[at..at + unit_bytes], &mut k)?;
        let n = (unit_elems - skip).min(span.cols - done);
        let pairs = k[skip..skip + n].iter().zip(&x[done..done + n]);
        let shift = e + W_FRAC as i32;
        sum += if shift >= 0 {
            (m << shift) * pairs.map(|(&k, &v)| k as i64 * v as i64).sum::<i64>()
        } else {
            pairs
                .map(|(&k, &v)| {
                    let p = m * k as i64;
                    p.signum() * scaled_magnitude(p.abs(), shift) * v as i64
                })
                .sum()
        };
        done += n;
    }
    Some(sum)
}

/// Fewest weights worth handing to another processor. Below this a part costs less to compute
/// than to pass on.
pub const MIN_PART_WEIGHTS: usize = 16 * 1024;

/// Who computes: the caller, and the crew if there is one (ADR-283).
#[derive(Clone, Copy, Default)]
struct Team {
    crew: Option<&'static Crew>,
    min_part: usize,
}

impl Team {
    /// Run `job` once for each of `parts`.
    fn run(&self, parts: usize, job: &(dyn Fn(usize) + Sync)) {
        match self.crew {
            Some(crew) => crew.run(parts, job),
            None => (0..parts).for_each(job),
        }
    }

    /// Rows in each part but the last, which may be shorter, of a job of `rows` rows that takes
    /// `weights` multiplications: one part for each processor, but none smaller than is worth
    /// handing over. All rows if the job is not worth cutting.
    fn part_rows(&self, rows: usize, weights: usize) -> usize {
        let parts = self.crew.map_or(1, |crew| {
            crew.processors()
                .min(MAX_PARTS)
                .min(weights / self.min_part.max(1))
        });
        rows.div_ceil(parts.max(1)).max(1)
    }
}

/// `out = W x`, one row of `W` per output.
fn matvec(buf: &[u8], span: Span, team: Team, x: &[i32], out: &mut [i32], sat: &mut u64) {
    let rows = |first: usize, out: &mut [i32], sat: &mut u64| {
        for (r, o) in out.iter_mut().enumerate() {
            let sum = dot(buf, span, first + r, x);
            *o = clamp_x((sum + (1 << (W_FRAC - 1))) >> W_FRAC, sat);
        }
    };
    let each = team.part_rows(span.rows, span.elems());
    if each >= out.len() {
        return rows(0, out, sat);
    }
    let parts = out.len().div_ceil(each);
    let mut chunks = out.chunks_mut(each);
    // A part is taken once, so its lock is never waited for: it is how the borrow checker knows.
    let work: [_; MAX_PARTS] =
        core::array::from_fn(|_| SpinLock::new((chunks.next().unwrap_or_default(), 0u64)));
    team.run(parts, &|part| {
        let mut own = work[part].lock();
        let (out, sat) = &mut *own;
        rows(part * each, out, sat);
    });
    *sat += work.iter().map(|w| w.lock().1).sum::<u64>();
}

/// The row of `W x` with the largest value, the first of them if several share it.
fn argmax_row(buf: &[u8], span: Span, team: Team, x: &[i32]) -> usize {
    let each = team.part_rows(span.rows, span.elems());
    let work: [SpinLock<(usize, i64)>; MAX_PARTS] =
        core::array::from_fn(|_| SpinLock::new((0, i64::MIN)));
    team.run(span.rows.div_ceil(each), &|part| {
        let mut best = work[part].lock();
        for r in part * each..((part + 1) * each).min(span.rows) {
            let v = dot(buf, span, r, x);
            if v > best.1 {
                *best = (r, v);
            }
        }
    });
    // Parts lie in row order, so the first of equals is the lowest row here too.
    let mut best = (0, i64::MIN);
    for own in &work {
        let own = *own.lock();
        if own.1 > best.1 {
            best = own;
        }
    }
    best.0
}

/// One part of a layer's attention: some heads' output, and the room they compute in.
struct Heads<'a> {
    out: &'a mut [i32],
    score: &'a mut [i64],
    hacc: &'a mut [i64],
    sat: u64,
}

/// Root-mean-square normalisation: `out = gain * x / sqrt(mean(x^2) + eps)`.
fn rmsnorm((gain, _): (&[u8], usize), eps: i64, x: &[i32], out: &mut [i32], sat: &mut u64) {
    let squares: i64 = x.iter().map(|&v| (v as i64 * v as i64) >> RMS_SHIFT).sum();
    let mean = squares / x.len() as i64 + eps;
    let root = (isqrt_u64((mean as u64) << RMS_ROOT_SHIFT) as i64).max(1);
    for ((o, &v), g) in out.iter_mut().zip(x).zip(gain.as_chunks::<ELEM_BYTES>().0) {
        *o = clamp_x(((v as i64 * weight(g)) << NORM_SHIFT) / root, sat);
    }
}

/// Rotary position embedding: rotate each leading pair of `head` by its own angle.
fn rotate(head: &mut [i32], sin: &[i64], cos: &[i64], saturations: &mut u64) {
    for (pair, (&s, &c)) in head
        .as_chunks_mut::<ROPE_PAIR>()
        .0
        .iter_mut()
        .zip(sin.iter().zip(cos))
    {
        let (a, b) = (pair[0] as i64, pair[1] as i64);
        let half = 1 << (Q30 - 1);
        pair[0] = clamp_x((a * c - b * s + half) >> Q30, saturations);
        pair[1] = clamp_x((a * s + b * c + half) >> Q30, saturations);
    }
}

/// `x * sigmoid(x)` for a Q16 `x`, in Q16.
fn silu(x: i32) -> i64 {
    let e = exp_neg_q30((x.unsigned_abs() as i64) << (Q30 - X_FRAC));
    let sigmoid = if x >= 0 {
        (ONE_Q30 << Q30) / (ONE_Q30 + e)
    } else {
        (e << Q30) / (ONE_Q30 + e)
    };
    (x as i64 * sigmoid + (1 << (Q30 - 1))) >> Q30
}

fn token_text<'a>(buf: &'a [u8], tokens: &[(u32, u32)], id: u32) -> &'a [u8] {
    let (off, len) = tokens[id as usize];
    &buf[off as usize..(off + len) as usize]
}

/// The id of the token whose text is exactly `text`. Where several share a text the highest
/// id answers, as llama.cpp's own table does.
fn lookup(buf: &[u8], tokens: &[(u32, u32)], sorted: &[u32], text: &[u8]) -> Option<u32> {
    let after = sorted.partition_point(|&id| token_text(buf, tokens, id) <= text);
    let id = *sorted.get(after.checked_sub(1)?)?;
    (token_text(buf, tokens, id) == text).then_some(id)
}

impl Engine {
    /// Take ownership of a model file's bytes and make it runnable, with a context of at most
    /// `ctx_cap` tokens. Everything the engine will ever allocate is allocated here.
    pub fn load(buf: Vec<u8>, ctx_cap: usize) -> Result<Engine, ModelRefusal> {
        Engine::load_as(buf, ctx_cap, false)
    }

    /// [`Engine::load`], but every matrix not stored as singles is kept in its blocks and
    /// decoded a row at a time as it is used (ADR-281): the model costs its file, not its file
    /// and four bytes a weight. The weights are the same, so are the tokens.
    pub fn load_on_blocks(buf: Vec<u8>, ctx_cap: usize) -> Result<Engine, ModelRefusal> {
        Engine::load_as(buf, ctx_cap, true)
    }

    fn load_as(mut buf: Vec<u8>, ctx_cap: usize, on_blocks: bool) -> Result<Engine, ModelRefusal> {
        let mut m = gguf::parse(&buf)?;
        let eps = f32_bits_to_fixed(m.rms_eps_bits, RMS_FRAC).ok_or(ModelRefusal::NonFinite)?;
        if !(0..=EPS_LIMIT).contains(&eps) {
            return Err(ModelRefusal::Dimensions);
        }
        let vocab = m.vocab();
        for c in buf[m.scores_off..m.scores_off + vocab * ELEM_BYTES]
            .as_chunks::<ELEM_BYTES>()
            .0
        {
            f32_bits_to_fixed(word(c), 0).ok_or(ModelRefusal::NonFinite)?;
        }
        // A tensor of singles becomes Q20 where it lies. Any other encoding is decoded into
        // room past the file's end, reserved once here (a loader that knows the model reserved
        // it already, and nothing moves), and the model is pointed at the decoded copy.
        let file_len = buf.len();
        let decoded = m.room_bytes(on_blocks);
        buf.try_reserve_exact(decoded)
            .map_err(|_| ModelRefusal::NoMemory)?;
        buf.resize(file_len + decoded, 0);
        let (file, room) = buf.split_at_mut(file_len);
        let mut used = 0;
        for i in 0..m.weights.len() {
            let span = m.weights[i];
            if span.enc == Encoding::F32 {
                convert(file, span)?;
                continue;
            }
            let src = &file[span.off..span.off + span.bytes()];
            if !gguf::decoded_at_load(span, on_blocks) {
                decode(src, span, |_| {})?;
                continue;
            }
            let bytes = span.elems() * ELEM_BYTES;
            let mut cells = room[used..used + bytes]
                .as_chunks_mut::<ELEM_BYTES>()
                .0
                .iter_mut();
            decode(src, span, |w| {
                if let Some(cell) = cells.next() {
                    *cell = w.to_le_bytes();
                }
            })?;
            let moved = Span {
                off: file_len + used,
                enc: Encoding::F32,
                ..span
            };
            m.retarget(span, moved);
            used += bytes;
        }

        let ctx = m.n_ctx.min(ctx_cap);
        if ctx == 0 {
            return Err(ModelRefusal::Dimensions);
        }
        let kv_dim = m.n_head_kv * m.head_dim;
        let cache = m
            .n_layer
            .checked_mul(ctx)
            .and_then(|n| n.checked_mul(kv_dim))
            .ok_or(ModelRefusal::NoMemory)?;
        let pairs = m.rope_dim / 2;
        let mut theta: Vec<i64> = try_vec(pairs)?;
        for i in 0..pairs {
            // theta_i = base^(-2i / rope_dim)
            theta.push(exp_neg_q30(
                2 * i as i64 * LN_ROPE_BASE_Q30 / m.rope_dim as i64,
            ));
        }
        let mut sorted: Vec<u32> = try_vec(vocab)?;
        sorted.extend(0..vocab as u32);
        sorted.sort_unstable_by(|&a, &b| {
            token_text(&buf, &m.tokens, a)
                .cmp(token_text(&buf, &m.tokens, b))
                .then(a.cmp(&b))
        });

        Ok(Engine {
            ctx,
            pos: 0,
            eps,
            inv_sqrt_head: isqrt_u64((1u64 << (2 * Q30)) / m.head_dim as u64) as i64,
            theta,
            sin: zeroed(pairs)?,
            cos: zeroed(pairs)?,
            x: zeroed(m.n_embd)?,
            xn: zeroed(m.n_embd)?,
            r: zeroed(m.n_embd)?,
            q: zeroed(m.n_embd)?,
            cat: zeroed(m.n_embd)?,
            gate: zeroed(m.n_ff)?,
            up: zeroed(m.n_ff)?,
            team: Team::default(),
            on_blocks,
            kcache: zeroed(cache)?,
            vcache: zeroed(cache)?,
            score: zeroed(ctx * m.n_head.min(MAX_PARTS))?,
            hacc: zeroed(m.head_dim * m.n_head.min(MAX_PARTS))?,
            sorted,
            esc: try_vec(ESCAPED_CAP)?,
            sym: try_vec(ESCAPED_CAP)?,
            pair: try_vec(ESCAPED_CAP)?,
            ids: try_vec(ESCAPED_CAP + 1)?,
            saturations: 0,
            buf,
            m,
        })
    }

    /// The loaded model's description.
    pub fn model(&self) -> &Model {
        &self.m
    }

    /// SHA-256 over every weight as the engine computes with it, tensor by tensor in file
    /// order. Two models with one digest are one model to the arithmetic, however each was
    /// stored.
    pub fn weights_digest(&self) -> [u8; 32] {
        let mut hash = Sha256::new();
        for &span in &self.m.weights {
            let src = &self.buf[span.off..span.off + span.bytes()];
            if span.enc == Encoding::F32 {
                hash.update(src);
                continue;
            }
            // Kept in its blocks: the Q20 a decoded copy would hold, in the same order.
            let _ = decode(src, span, |w| hash.update(&w.to_le_bytes()));
        }
        hash.finalize()
    }

    /// Compute products and attention across `crew` from now on, in parts of `min_part` weights up
    /// ([`MIN_PART_WEIGHTS`] unless a test wants the smallest product cut). The tokens are the
    /// ones a single processor computes.
    pub fn employ(&mut self, crew: &'static Crew, min_part: usize) {
        self.team = Team {
            crew: Some(crew),
            min_part,
        };
    }

    /// Whether matrices are computed on their blocks (ADR-281).
    pub fn on_blocks(&self) -> bool {
        self.on_blocks
    }

    /// Tokens the context holds.
    pub fn context(&self) -> usize {
        self.ctx
    }

    /// Tokens placed so far.
    pub fn position(&self) -> usize {
        self.pos
    }

    /// Forget the sequence so far. The next token is placed at position zero.
    pub fn reset(&mut self) {
        self.pos = 0;
    }

    /// Tokenize `text` the way llama.cpp's SentencePiece tokenizer does: the highest-scoring
    /// neighbouring pair that is itself a token is merged, leftmost first among equals, until
    /// none is left. The ids are returned from the engine's own buffer.
    pub fn encode(&mut self, text: &[u8]) -> Result<&[u32], InferRefusal> {
        if text.len() > PROMPT_CAP {
            return Err(InferRefusal::PromptTooLong);
        }
        let Engine {
            buf,
            m,
            sorted,
            esc,
            sym,
            pair,
            ids,
            ..
        } = self;
        let find = |text: &[u8]| lookup(buf, &m.tokens, sorted, text);
        let key =
            |id: u32| f32_bits_order_key(word_at(buf, m.scores_off + id as usize * ELEM_BYTES));
        ids.clear();
        if m.add_bos {
            ids.push(m.bos);
        }
        if text.is_empty() {
            return Ok(&ids[..]);
        }

        esc.clear();
        if m.add_space_prefix {
            esc.extend_from_slice(&ESCAPED_SPACE);
        }
        for &b in text {
            if b == b' ' {
                esc.extend_from_slice(&ESCAPED_SPACE);
            } else {
                esc.push(b);
            }
        }
        sym.clear();
        let mut at = 0;
        while at < esc.len() {
            let len = (UTF8_LEN[(esc[at] >> 4) as usize] as usize).min(esc.len() - at);
            sym.push((at as u16, len as u16));
            at += len;
        }
        let joined = |sym: &[(u16, u16)], i: usize| {
            let (start, len) = sym[i];
            let end = start as usize + len as usize + sym[i + 1].1 as usize;
            find(&esc[start as usize..end]).unwrap_or(NO_TOKEN)
        };
        pair.clear();
        for i in 0..sym.len() - 1 {
            pair.push(joined(sym, i));
        }
        loop {
            let mut best: Option<(usize, i64)> = None;
            for (i, &id) in pair.iter().enumerate() {
                if id != NO_TOKEN && best.is_none_or(|(_, k)| key(id) > k) {
                    best = Some((i, key(id)));
                }
            }
            let Some((i, _)) = best else { break };
            sym[i].1 += sym[i + 1].1;
            sym.remove(i + 1);
            pair.remove(i);
            if i < pair.len() {
                pair[i] = joined(sym, i);
            }
            if i > 0 {
                pair[i - 1] = joined(sym, i - 1);
            }
        }
        for &(start, len) in sym.iter() {
            let piece = &esc[start as usize..start as usize + len as usize];
            if let Some(id) = find(piece) {
                ids.push(id);
                continue;
            }
            // Not a token on its own: one byte token per byte.
            for &b in piece {
                let name = [
                    b'<',
                    b'0',
                    b'x',
                    HEX_UPPER[(b >> 4) as usize],
                    HEX_UPPER[(b & 15) as usize],
                    b'>',
                ];
                ids.push(find(&name).or_else(|| find(&[b])).unwrap_or(m.unknown));
            }
        }
        Ok(&ids[..])
    }

    /// The bytes a token prints as. Control and unknown tokens print nothing.
    pub fn piece(&self, token: u32, out: &mut [u8; MAX_TOKEN_LEN]) -> usize {
        if token as usize >= self.m.vocab() {
            return 0;
        }
        let text = token_text(&self.buf, &self.m.tokens, token);
        let kind = word_at(&self.buf, self.m.types_off + token as usize * ELEM_BYTES) as i32;
        match kind {
            TOKEN_BYTE if text.len() == BYTE_TOKEN_LEN => {
                let nibble = |c: u8| HEX_UPPER.iter().position(|&h| h == c).unwrap_or(0) as u8;
                out[0] = nibble(text[3]) << 4 | nibble(text[4]);
                1
            }
            TOKEN_NORMAL => {
                let (mut i, mut n) = (0, 0);
                while i < text.len() {
                    if text[i..].starts_with(&ESCAPED_SPACE) {
                        out[n] = b' ';
                        i += ESCAPED_SPACE.len();
                    } else {
                        out[n] = text[i];
                        i += 1;
                    }
                    n += 1;
                }
                n
            }
            TOKEN_BYTE | TOKEN_USER_DEFINED => {
                out[..text.len()].copy_from_slice(text);
                text.len()
            }
            _ => 0,
        }
    }

    /// Place `token` at the next position and run it through every block.
    pub fn advance(&mut self, token: u32) -> Result<(), InferRefusal> {
        if token as usize >= self.m.vocab() {
            return Err(InferRefusal::BadToken);
        }
        if self.pos >= self.ctx {
            return Err(InferRefusal::ContextFull);
        }
        let Engine {
            buf,
            m,
            ctx,
            pos,
            eps,
            inv_sqrt_head,
            theta,
            sin,
            cos,
            x,
            xn,
            r,
            q,
            cat,
            gate,
            up,
            team,
            kcache,
            vcache,
            score,
            hacc,
            saturations: sat,
            ..
        } = self;
        let (pos, ctx, eps, inv) = (*pos, *ctx, *eps, *inv_sqrt_head as i128);
        let team = *team;
        let hd = m.head_dim;
        let kv_dim = m.n_head_kv * hd;
        let rep = m.n_head / m.n_head_kv;

        row_q20(buf, m.token_embd, token as usize, |i, w| {
            x[i] = clamp_x(w as i64 >> (W_FRAC - X_FRAC), sat);
        });
        for ((s, c), &t) in sin.iter_mut().zip(cos.iter_mut()).zip(theta.iter()) {
            (*s, *c) = sin_cos_q30(pos as i64 * t);
        }

        for (l, layer) in m.layers.iter().enumerate() {
            let base = l * ctx * kv_dim;
            let here = base + pos * kv_dim;
            rmsnorm(tensor(buf, layer.attn_norm), eps, x, xn, sat);
            matvec(buf, layer.attn_q, team, xn, q, sat);
            matvec(
                buf,
                layer.attn_k,
                team,
                xn,
                &mut kcache[here..here + kv_dim],
                sat,
            );
            matvec(
                buf,
                layer.attn_v,
                team,
                xn,
                &mut vcache[here..here + kv_dim],
                sat,
            );
            for head in q.chunks_exact_mut(hd) {
                rotate(head, sin, cos, sat);
            }
            for head in kcache[here..here + kv_dim].chunks_exact_mut(hd) {
                rotate(head, sin, cos, sat);
            }
            // Every head reads the caches and writes its own stretch of `cat`. Each weighs every
            // position's key and then its value.
            let each = team.part_rows(m.n_head, 2 * m.n_head * hd * (pos + 1));
            let mut outs = cat.chunks_mut(each * hd);
            let mut scores = score.chunks_mut(ctx);
            let mut haccs = hacc.chunks_mut(hd);
            let work: [SpinLock<Heads>; MAX_PARTS] = core::array::from_fn(|_| {
                SpinLock::new(Heads {
                    out: outs.next().unwrap_or_default(),
                    score: scores.next().unwrap_or_default(),
                    hacc: haccs.next().unwrap_or_default(),
                    sat: 0,
                })
            });
            let (q_all, keys, values) = (&*q, &*kcache, &*vcache);
            team.run(m.n_head.div_ceil(each), &|part| {
                let own = &mut *work[part].lock();
                for (i, out) in own.out.chunks_exact_mut(hd).enumerate() {
                    let h = part * each + i;
                    // Several query heads share one key/value head.
                    let shared = (h / rep) * hd;
                    let qh = &q_all[h * hd..(h + 1) * hd];
                    let mut max = i64::MIN;
                    for (t, s) in own.score[..=pos].iter_mut().enumerate() {
                        let at = base + t * kv_dim + shared;
                        let dot: i64 = qh
                            .iter()
                            .zip(&keys[at..at + hd])
                            .map(|(&a, &b)| a as i64 * b as i64)
                            .sum();
                        // Q32 times 1/sqrt(head_dim) in Q30, kept at Q30.
                        *s = ((dot as i128 * inv) >> (2 * X_FRAC)) as i64;
                        max = max.max(*s);
                    }
                    let mut sum = 0i64;
                    for s in own.score[..=pos].iter_mut() {
                        *s = exp_neg_q30(max - *s);
                        sum += *s;
                    }
                    own.hacc.fill(0);
                    for (t, &e) in own.score[..=pos].iter().enumerate() {
                        let p = (e << P_FRAC) / sum;
                        let at = base + t * kv_dim + shared;
                        for (a, &v) in own.hacc.iter_mut().zip(&values[at..at + hd]) {
                            *a += p * v as i64;
                        }
                    }
                    for (o, &a) in out.iter_mut().zip(own.hacc.iter()) {
                        *o = clamp_x((a + (1 << (P_FRAC - 1))) >> P_FRAC, &mut own.sat);
                    }
                }
            });
            *sat += work.iter().map(|w| w.lock().sat).sum::<u64>();
            matvec(buf, layer.attn_output, team, cat, r, sat);
            for (o, &d) in x.iter_mut().zip(r.iter()) {
                *o = clamp_x(*o as i64 + d as i64, sat);
            }

            rmsnorm(tensor(buf, layer.ffn_norm), eps, x, xn, sat);
            matvec(buf, layer.ffn_gate, team, xn, gate, sat);
            matvec(buf, layer.ffn_up, team, xn, up, sat);
            for (g, &u) in gate.iter_mut().zip(up.iter()) {
                *g = clamp_x((silu(*g) * u as i64 + (1 << (X_FRAC - 1))) >> X_FRAC, sat);
            }
            matvec(buf, layer.ffn_down, team, gate, r, sat);
            for (o, &d) in x.iter_mut().zip(r.iter()) {
                *o = clamp_x(*o as i64 + d as i64, sat);
            }
        }
        self.pos += 1;
        Ok(())
    }

    /// The most likely next token after everything placed so far: the first of the highest
    /// logits, as a greedy sampler picks.
    pub fn argmax(&mut self) -> u32 {
        let Engine {
            buf,
            m,
            eps,
            x,
            xn,
            team,
            saturations,
            ..
        } = self;
        rmsnorm(tensor(buf, m.output_norm), *eps, x, xn, saturations);
        argmax_row(buf, m.output, *team, xn) as u32
    }

    /// Answer `prompt`: start a fresh sequence, place the prompt, then emit up to `max_new`
    /// tokens' bytes through `emit`, stopping at the model's end-of-text token or when the
    /// context fills.
    pub fn generate(
        &mut self,
        prompt: &[u8],
        max_new: usize,
        mut emit: impl FnMut(&[u8]),
    ) -> Result<Generated, InferRefusal> {
        self.reset();
        let prompt_tokens = self.encode(prompt)?.len();
        if prompt_tokens == 0 || prompt_tokens > self.ctx {
            return Err(InferRefusal::PromptTooLong);
        }
        let mut digest = Sha256::new();
        for i in 0..prompt_tokens {
            let id = self.ids[i];
            digest.update(&id.to_le_bytes());
            self.advance(id)?;
        }
        let mut piece = [0u8; MAX_TOKEN_LEN];
        let mut new_tokens = 0;
        let stop = loop {
            if new_tokens == max_new {
                break Stop::Limit;
            }
            if self.pos == self.ctx {
                break Stop::ContextFull;
            }
            let next = self.argmax();
            if next == self.m.eos {
                break Stop::EndOfText;
            }
            digest.update(&next.to_le_bytes());
            let n = self.piece(next, &mut piece);
            emit(&piece[..n]);
            new_tokens += 1;
            self.advance(next)?;
        };
        Ok(Generated {
            prompt_tokens,
            new_tokens,
            stop,
            digest: digest.finalize(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    /// [`dot_scaled`] is the sum [`row_q20`]'s decoded row gives (ADR-282), for scales on both
    /// sides of Q20's quantum (subnormal halves included), either sign, and rows that start
    /// inside a block and cross into the next.
    #[test]
    fn a_row_on_its_integers_is_the_row_decoded() {
        const COLS: usize = 24;
        const ROWS: usize = 4;
        let mut seed = 0x2820_u32;
        let mut next = move || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            seed >> 8
        };
        let x: Vec<i32> = (0..COLS).map(|_| (next() % 2048) as i32 - 1024).collect();
        let mut row = [0i32; COLS];
        for enc in [Encoding::Q4_0, Encoding::Q8_0] {
            let (unit_elems, unit_bytes) = enc.unit();
            // Exponent fields below 5 put the scale's quantum below Q20's (`e + 20 < 0`); above
            // 17 a `Q8_0` weight can leave the i32 Q20 the load proves every weight fits.
            for exp in 0..=17u16 {
                for sign in [0, 0x8000u16] {
                    let h = sign | exp << 10 | (next() as u16 & 0x3ff);
                    let blocks = ROWS * COLS / unit_elems;
                    let mut buf = vec![0u8; blocks * unit_bytes];
                    for b in buf.chunks_exact_mut(unit_bytes) {
                        b[..2].copy_from_slice(&h.to_le_bytes());
                        b[2..].iter_mut().for_each(|q| *q = next() as u8);
                    }
                    let span = Span {
                        off: 0,
                        rows: ROWS,
                        cols: COLS,
                        enc,
                    };
                    for r in 0..ROWS {
                        row_q20(&buf, span, r, |i, w| row[i] = w);
                        let want: i64 =
                            row.iter().zip(&x).map(|(&w, &v)| w as i64 * v as i64).sum();
                        assert_eq!(
                            dot_scaled(&buf, span, r, &x),
                            Some(want),
                            "{enc:?} {h:#06x} row {r}"
                        );
                    }
                }
            }
        }
    }
}
