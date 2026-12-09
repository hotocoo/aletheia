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
//! Scope, stated: greedy decoding only, one sequence, scalar arithmetic. Agreement with
//! llama.cpp's floating-point answer is measured, not assumed (`tests/infer.rs`).

use alloc::vec::Vec;

use crate::crypto::Sha256;
use crate::fixmath::{
    exp_neg_q30, f16_bits_to_fixed, f32_bits_order_key, f32_bits_to_fixed, isqrt_u64, shift_round,
    sin_cos_q30, F16_EXACT_FRAC, ONE_Q30, Q30,
};
use crate::gguf::{
    self, try_vec, Encoding, Model, ModelRefusal, Span, BLOCK_ELEMS, ELEM_BYTES, HALF_BYTES,
    MAX_TOKEN_LEN, Q4_BLOCK_BYTES, Q8_BLOCK_BYTES,
};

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
    kcache: Vec<i32>,
    vcache: Vec<i32>,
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
    let w = i32::try_from(v.ok_or(ModelRefusal::NonFinite)?)
        .map_err(|_| ModelRefusal::WeightOutOfDomain)?;
    *l1 += (w as i64).abs();
    *cell = w.to_le_bytes();
    Ok(())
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

/// What a `Q4_0` element is stored as, less this, is its value in scale units.
const Q4_BIAS: i64 = 8;
const NIBBLE_BITS: u32 = 4;
const NIBBLE_MASK: u8 = 0xf;

/// The half at byte `at` of `src`.
fn half_at(src: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([src[at], src[at + 1]])
}

/// `q` scale units of the block scale `scale`, in Q20: the product is exact, and it is rounded
/// once, the way the same value read from a single would be.
fn scaled(q: i64, scale: u16) -> Option<i64> {
    let p = q * f16_bits_to_fixed(scale, F16_EXACT_FRAC)?;
    let mag = shift_round(p.abs(), W_FRAC as i32 - F16_EXACT_FRAC as i32);
    Some(if p < 0 { -mag } else { mag })
}

/// Fill `out` with a tensor's weights as Q20, element `i` being `value(i)`, under the proof
/// [`convert`] makes for a tensor of singles.
fn settle(
    out: &mut [u8],
    cols: usize,
    mut value: impl FnMut(usize) -> Option<i64>,
) -> Result<(), ModelRefusal> {
    for (r, row) in out.chunks_exact_mut(cols * ELEM_BYTES).enumerate() {
        let mut l1 = 0i64;
        for (c, cell) in row.as_chunks_mut::<ELEM_BYTES>().0.iter_mut().enumerate() {
            seal(cell, value(r * cols + c), &mut l1)?;
        }
        light(l1)?;
    }
    Ok(())
}

/// Decode a tensor that is not stored as singles from `src`, its bytes in the file, into
/// `out` as Q20 (ADR-279). The encoding is chosen once for the tensor; what the engine
/// computes with afterwards is the same four bytes a tensor of singles becomes.
fn decode(src: &[u8], out: &mut [u8], span: Span) -> Result<(), ModelRefusal> {
    match span.enc {
        Encoding::F32 => Ok(()),
        Encoding::F16 => settle(out, span.cols, |i| {
            f16_bits_to_fixed(half_at(src, i * HALF_BYTES), W_FRAC)
        }),
        Encoding::Q8 => settle(out, span.cols, |i| {
            let block = i / BLOCK_ELEMS * Q8_BLOCK_BYTES;
            let q = src[block + HALF_BYTES + i % BLOCK_ELEMS] as i8;
            scaled(q as i64, half_at(src, block))
        }),
        Encoding::Q4 => settle(out, span.cols, |i| {
            let block = i / BLOCK_ELEMS * Q4_BLOCK_BYTES;
            let (k, half) = (i % BLOCK_ELEMS, BLOCK_ELEMS / 2);
            let byte = src[block + HALF_BYTES + k % half];
            let nibble = if k < half {
                byte & NIBBLE_MASK
            } else {
                byte >> NIBBLE_BITS
            };
            scaled(nibble as i64 - Q4_BIAS, half_at(src, block))
        }),
    }
}

/// `out = W x`, one row of `W` per output.
fn matvec((w, cols): (&[u8], usize), x: &[i32], out: &mut [i32], saturations: &mut u64) {
    for (row, o) in w.chunks_exact(cols * ELEM_BYTES).zip(out.iter_mut()) {
        let acc: i64 = row
            .as_chunks::<ELEM_BYTES>()
            .0
            .iter()
            .zip(x)
            .map(|(c, &v)| weight(c) * v as i64)
            .sum();
        *o = clamp_x((acc + (1 << (W_FRAC - 1))) >> W_FRAC, saturations);
    }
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
    pub fn load(mut buf: Vec<u8>, ctx_cap: usize) -> Result<Engine, ModelRefusal> {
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
        let decoded = m.decoded_bytes();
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
            let bytes = span.elems() * ELEM_BYTES;
            decode(
                &file[span.off..span.off + span.bytes()],
                &mut room[used..used + bytes],
                span,
            )?;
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
            kcache: zeroed(cache)?,
            vcache: zeroed(cache)?,
            score: zeroed(ctx)?,
            hacc: zeroed(m.head_dim)?,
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
        for span in &self.m.weights {
            hash.update(&self.buf[span.off..span.off + span.bytes()]);
        }
        hash.finalize()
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
            kcache,
            vcache,
            score,
            hacc,
            saturations: sat,
            ..
        } = self;
        let (pos, ctx, eps, inv) = (*pos, *ctx, *eps, *inv_sqrt_head as i128);
        let hd = m.head_dim;
        let kv_dim = m.n_head_kv * hd;
        let rep = m.n_head / m.n_head_kv;

        let row = m.token_embd.off + token as usize * m.n_embd * ELEM_BYTES;
        for (o, c) in x.iter_mut().zip(buf[row..].as_chunks::<ELEM_BYTES>().0) {
            *o = clamp_x(weight(c) >> (W_FRAC - X_FRAC), sat);
        }
        for ((s, c), &t) in sin.iter_mut().zip(cos.iter_mut()).zip(theta.iter()) {
            (*s, *c) = sin_cos_q30(pos as i64 * t);
        }

        for (l, layer) in m.layers.iter().enumerate() {
            let base = l * ctx * kv_dim;
            let here = base + pos * kv_dim;
            rmsnorm(tensor(buf, layer.attn_norm), eps, x, xn, sat);
            matvec(tensor(buf, layer.attn_q), xn, q, sat);
            matvec(
                tensor(buf, layer.attn_k),
                xn,
                &mut kcache[here..here + kv_dim],
                sat,
            );
            matvec(
                tensor(buf, layer.attn_v),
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
            for (h, out) in cat.chunks_exact_mut(hd).enumerate() {
                // Several query heads share one key/value head.
                let shared = (h / rep) * hd;
                let qh = &q[h * hd..(h + 1) * hd];
                let mut max = i64::MIN;
                for (t, s) in score[..=pos].iter_mut().enumerate() {
                    let at = base + t * kv_dim + shared;
                    let dot: i64 = qh
                        .iter()
                        .zip(&kcache[at..at + hd])
                        .map(|(&a, &b)| a as i64 * b as i64)
                        .sum();
                    // Q32 times 1/sqrt(head_dim) in Q30, kept at Q30.
                    *s = ((dot as i128 * inv) >> (2 * X_FRAC)) as i64;
                    max = max.max(*s);
                }
                let mut sum = 0i64;
                for s in score[..=pos].iter_mut() {
                    *s = exp_neg_q30(max - *s);
                    sum += *s;
                }
                hacc.fill(0);
                for (t, &e) in score[..=pos].iter().enumerate() {
                    let p = (e << P_FRAC) / sum;
                    let at = base + t * kv_dim + shared;
                    for (a, &v) in hacc.iter_mut().zip(&vcache[at..at + hd]) {
                        *a += p * v as i64;
                    }
                }
                for (o, &a) in out.iter_mut().zip(hacc.iter()) {
                    *o = clamp_x((a + (1 << (P_FRAC - 1))) >> P_FRAC, sat);
                }
            }
            matvec(tensor(buf, layer.attn_output), cat, r, sat);
            for (o, &d) in x.iter_mut().zip(r.iter()) {
                *o = clamp_x(*o as i64 + d as i64, sat);
            }

            rmsnorm(tensor(buf, layer.ffn_norm), eps, x, xn, sat);
            matvec(tensor(buf, layer.ffn_gate), xn, gate, sat);
            matvec(tensor(buf, layer.ffn_up), xn, up, sat);
            for (g, &u) in gate.iter_mut().zip(up.iter()) {
                *g = clamp_x((silu(*g) * u as i64 + (1 << (X_FRAC - 1))) >> X_FRAC, sat);
            }
            matvec(tensor(buf, layer.ffn_down), gate, r, sat);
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
            saturations,
            ..
        } = self;
        rmsnorm(tensor(buf, m.output_norm), *eps, x, xn, saturations);
        let (w, cols) = tensor(buf, m.output);
        let mut best = (0u32, i64::MIN);
        for (id, row) in w.chunks_exact(cols * ELEM_BYTES).enumerate() {
            let logit: i64 = row
                .as_chunks::<ELEM_BYTES>()
                .0
                .iter()
                .zip(xn.iter())
                .map(|(c, &v)| weight(c) * v as i64)
                .sum();
            if logit > best.1 {
                best = (id as u32, logit);
            }
        }
        best.0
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
