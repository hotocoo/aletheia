//! Every weight encoding llama.cpp reads, decoded in integers (ADR-280).
//!
//! Each decoder mirrors ggml's `dequantize_row_*` for its type (llama.cpp
//! `ggml/src/ggml-quants.c`, at the commit `third_party/ggml-tables.pin` names), field for field
//! and element for element. ggml computes in single precision; every one of its formulas is a
//! product of a half-precision (or 8-bit float) scale and small integers, which is exact in a
//! single, with at most one addition after it. So the value is computed here exactly, in an
//! `i128` mantissa and a power of two, and rounded ONCE to a single the way the hardware rounds
//! (to nearest, ties to even, subnormals kept). The result is the bit pattern ggml produces,
//! up to the sign of a zero and the payload of a NaN, which `kernel-core/tests/infer.rs` checks
//! against blocks ggml itself decoded (`docs/evidence/infer002/vectors.txt`).
//!
//! A decoder writes IEEE-754 single bit patterns; the engine turns them into its Q20 weights with
//! the same conversion a tensor of singles goes through. An input that is an infinity or a NaN
//! (a half scale, an FP8 element) makes every element computed from it a NaN, which the engine
//! refuses at load.

use crate::ggmltables::{
    IQ1S_GRID, IQ2S_GRID, IQ2XS_GRID, IQ2XXS_GRID, IQ3S_GRID, IQ3XXS_GRID, KMASK_IQ2XS,
    KSIGNS_IQ2XS, KVALUES_FP4, KVALUES_IQ4NL,
};
use crate::gguf::Encoding;

/// The most elements one block of any encoding holds: ggml's super-block, `QK_K`.
pub const MAX_BLOCK: usize = 256;
/// A quiet NaN: what an element computed from a non-finite input becomes.
pub const NAN_BITS: u32 = 0x7fc0_0000;

// IEEE-754 single precision.
const F32_SIGN: u32 = 0x8000_0000;
const F32_INF: u32 = 0x7f80_0000;
const F32_MANTISSA_BITS: i32 = 23;
const F32_HIDDEN: u128 = 1 << F32_MANTISSA_BITS;
const F32_EXP_BIAS: i32 = 127;
/// The exponent of a single's least significant bit when the single is subnormal.
const F32_MIN_QUANTUM_EXP: i32 = -149;
/// The largest biased exponent field of a finite single.
const F32_MAX_EXP_FIELD: i32 = 254;
const F32_EXP_FIELD_MASK: u32 = 0xff;

// IEEE-754 half precision.
const F16_MANTISSA_BITS: u32 = 10;
const F16_MANTISSA_MASK: u16 = 0x3ff;
const F16_EXP_MASK: u16 = 0x1f;
const F16_SIGN: u16 = 0x8000;
/// A normal half is `(1024 + mantissa) * 2^(exponent - 25)`; a subnormal `mantissa * 2^-24`.
const F16_EXP_TO_INTEGER: i32 = 25;
const F16_SUBNORMAL_EXP: i32 = -24;

/// bfloat16 is the top half of a single.
const BF16_SHIFT: u32 = 16;

// OCP FP8 E4M3 and ggml's unsigned UE4M3 scale: four exponent bits biased by 7, three mantissa
// bits. A normal value is `(8 + mantissa) * 2^(exponent - 10)`, a subnormal `mantissa * 2^-9`.
const E4M3_MANTISSA_BITS: u32 = 3;
const E4M3_MANTISSA_MASK: u8 = 0x7;
const E4M3_EXP_MASK: u8 = 0xf;
const E4M3_HIDDEN: i128 = 8;
const E4M3_EXP_TO_INTEGER: i32 = 10;
const E4M3_SUBNORMAL_EXP: i32 = -9;
const E4M3_SIGN: u8 = 0x80;
/// The magnitude bits; all set is a NaN in FP8, and zero in ggml's UE4M3.
const E4M3_MAGNITUDE: u8 = 0x7f;
/// The power of two an E8M0 scale is offset by, halved as ggml's MXFP4 convention wants:
/// `2^(e - 128)`.
const E8M0_HALF_BIAS: i32 = 128;

/// A value `m * 2^e`, exact.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Exact {
    m: i128,
    e: i32,
}

/// An exact value, or `None` for one computed from an infinity or a NaN.
type Val = Option<Exact>;

impl Exact {
    const fn int(v: i64) -> Exact {
        Exact { m: v as i128, e: 0 }
    }

    const fn pow2(e: i32) -> Exact {
        Exact { m: 1, e }
    }

    fn mul(self, o: Exact) -> Exact {
        Exact {
            m: self.m * o.m,
            e: self.e + o.e,
        }
    }

    /// The sum, with both terms brought to the smaller exponent. The terms ggml adds are
    /// products of halves and small integers, a few dozen bits apart at most, so the shift
    /// cannot overflow the mantissa.
    fn add(self, o: Exact) -> Exact {
        // A zero's exponent says nothing; aligning to it could shift the other term out.
        if o.m == 0 {
            return self;
        }
        if self.m == 0 {
            return o;
        }
        let e = self.e.min(o.e);
        Exact {
            m: (self.m << (self.e - e) as u32) + (o.m << (o.e - e) as u32),
            e,
        }
    }

    fn neg(self) -> Exact {
        Exact {
            m: -self.m,
            e: self.e,
        }
    }
}

fn mul(a: Val, b: Val) -> Val {
    Some(a?.mul(b?))
}

fn add(a: Val, b: Val) -> Val {
    Some(a?.add(b?))
}

fn int(v: i64) -> Val {
    Some(Exact::int(v))
}

/// `mag >> shift`, rounded to nearest with ties to even.
fn round_even(mag: u128, shift: u32) -> u128 {
    if shift >= u128::BITS {
        return 0;
    }
    let kept = mag >> shift;
    let rest = mag & ((1u128 << shift) - 1);
    let half = 1u128 << (shift - 1);
    if rest > half || (rest == half && kept & 1 == 1) {
        kept + 1
    } else {
        kept
    }
}

/// The single nearest to `m * 2^e`, ties to even, as its bit pattern: what one IEEE-754
/// operation returns for that exact result. A result too large is an infinity.
pub fn nearest_single(m: i128, e: i32) -> u32 {
    round_to_f32(Some(Exact { m, e }))
}

/// [`nearest_single`] of `v`; `None` is a NaN.
fn round_to_f32(v: Val) -> u32 {
    let Some(v) = v else { return NAN_BITS };
    if v.m == 0 {
        return 0;
    }
    let sign = if v.m < 0 { F32_SIGN } else { 0 };
    let mag = v.m.unsigned_abs();
    let top = v.e + (u128::BITS - mag.leading_zeros()) as i32 - 1;
    let mut quantum = (top - F32_MANTISSA_BITS).max(F32_MIN_QUANTUM_EXP);
    let mut r = if quantum <= v.e {
        mag << (v.e - quantum) as u32
    } else {
        round_even(mag, (quantum - v.e) as u32)
    };
    if r == F32_HIDDEN << 1 {
        r >>= 1;
        quantum += 1;
    }
    if r < F32_HIDDEN {
        // Subnormal (or rounded to zero): the quantum is the smallest one.
        return sign | r as u32;
    }
    let field = quantum + F32_MANTISSA_BITS + F32_EXP_BIAS;
    if field > F32_MAX_EXP_FIELD {
        return sign | F32_INF;
    }
    sign | (field as u32) << F32_MANTISSA_BITS | (r - F32_HIDDEN) as u32
}

/// An IEEE-754 half, exactly.
fn half(bits: u16) -> Val {
    let exp = (bits >> F16_MANTISSA_BITS) & F16_EXP_MASK;
    if exp == F16_EXP_MASK {
        return None;
    }
    let mant = (bits & F16_MANTISSA_MASK) as i128;
    let v = if exp == 0 {
        Exact {
            m: mant,
            e: F16_SUBNORMAL_EXP,
        }
    } else {
        Exact {
            m: mant | 1 << F16_MANTISSA_BITS,
            e: exp as i32 - F16_EXP_TO_INTEGER,
        }
    };
    Some(if bits & F16_SIGN != 0 { v.neg() } else { v })
}

/// An IEEE-754 single, exactly.
fn single(bits: u32) -> Val {
    let field = ((bits >> F32_MANTISSA_BITS) & F32_EXP_FIELD_MASK) as i32;
    if field == F32_EXP_FIELD_MASK as i32 {
        return None;
    }
    let mant = (bits & (F32_HIDDEN as u32 - 1)) as i128;
    let v = if field == 0 {
        Exact {
            m: mant,
            e: F32_MIN_QUANTUM_EXP,
        }
    } else {
        Exact {
            m: mant | F32_HIDDEN as i128,
            e: field - F32_EXP_BIAS - F32_MANTISSA_BITS,
        }
    };
    Some(if bits & F32_SIGN != 0 { v.neg() } else { v })
}

/// An E4M3 magnitude (`ax` without its sign bit), exactly.
fn e4m3_magnitude(ax: u8) -> Exact {
    let exp = (ax >> E4M3_MANTISSA_BITS) & E4M3_EXP_MASK;
    let man = (ax & E4M3_MANTISSA_MASK) as i128;
    if exp == 0 {
        Exact {
            m: man,
            e: E4M3_SUBNORMAL_EXP,
        }
    } else {
        Exact {
            m: E4M3_HIDDEN + man,
            e: exp as i32 - E4M3_EXP_TO_INTEGER,
        }
    }
}

/// ggml's `ggml_f8_e4m3_to_fp32`: OCP FP8 E4M3, both all-ones magnitudes a NaN.
fn f8_e4m3(x: u8) -> Val {
    let ax = x & E4M3_MAGNITUDE;
    if ax == E4M3_MAGNITUDE {
        return None;
    }
    let v = e4m3_magnitude(ax);
    Some(if x & E4M3_SIGN != 0 { v.neg() } else { v })
}

/// ggml's `ggml_ue4m3_to_fp32`: the NVFP4 scale, halved. `0x00` and `0x7f` are zero and the
/// sign bit is ignored, as ggml reads it.
fn ue4m3(x: u8) -> Val {
    if x == 0 || x == E4M3_MAGNITUDE {
        return int(0);
    }
    // `(x >> 3) & 0xf` drops the top bit, as ggml's does.
    Some(e4m3_magnitude(x).mul(Exact::pow2(-1)))
}

/// ggml's `GGML_E8M0_TO_FP32_HALF`: the MXFP4 scale, `2^(x - 128)`.
fn e8m0_half(x: u8) -> Val {
    Some(Exact::pow2(x as i32 - E8M0_HALF_BIAS))
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn half_at(b: &[u8], at: usize) -> Val {
    half(u16_at(b, at))
}

/// Byte `j` of a grid entry, as ggml reads it through a byte pointer (little-endian).
fn grid_byte(entry: u64, j: usize) -> u8 {
    (entry >> (8 * j)) as u8
}

/// `+1` or `-1` as ggml's `(signs & kmask_iq2xs[j] ? -1.f : 1.f)`.
fn sign_of(signs: u8, j: usize) -> i64 {
    if signs & KMASK_IQ2XS[j] != 0 {
        -1
    } else {
        1
    }
}

/// Decode one block of `enc` from `src` (exactly one unit of the encoding's bytes) into `out`
/// (exactly one unit of its elements) as IEEE-754 single bit patterns. `Encoding::F32` is
/// copied as it is.
pub fn decode_block(enc: Encoding, src: &[u8], out: &mut [u32]) {
    let mut put = |i: usize, v: Val| out[i] = round_to_f32(v);
    match enc {
        Encoding::F32 => put(0, single(u32_at(src, 0))),
        Encoding::F16 => put(0, half_at(src, 0)),
        Encoding::BF16 => put(0, single((u16_at(src, 0) as u32) << BF16_SHIFT)),
        Encoding::F8_E4M3 => put(0, f8_e4m3(src[0])),
        Encoding::Q1_0 => q1_0(src, &mut put),
        Encoding::Q2_0 => q2_0(src, &mut put),
        Encoding::Q4_0 => q4_0(src, &mut put),
        Encoding::Q4_1 => q4_1(src, &mut put),
        Encoding::Q5_0 => q5_0(src, &mut put),
        Encoding::Q5_1 => q5_1(src, &mut put),
        Encoding::Q8_0 => q8_0(src, &mut put),
        Encoding::MXFP4 => mxfp4(src, &mut put),
        Encoding::NVFP4 => nvfp4(src, &mut put),
        Encoding::Q2_K => q2_k(src, &mut put),
        Encoding::Q3_K => q3_k(src, &mut put),
        Encoding::Q4_K => q4_k(src, &mut put),
        Encoding::Q5_K => q5_k(src, &mut put),
        Encoding::Q6_K => q6_k(src, &mut put),
        Encoding::IQ2_XXS => iq2_xxs(src, &mut put),
        Encoding::IQ2_XS => iq2_xs(src, &mut put),
        Encoding::IQ2_S => iq2_s(src, &mut put),
        Encoding::IQ3_XXS => iq3_xxs(src, &mut put),
        Encoding::IQ3_S => iq3_s(src, &mut put),
        Encoding::IQ1_S => iq1_s(src, &mut put),
        Encoding::IQ1_M => iq1_m(src, &mut put),
        Encoding::IQ4_NL => iq4_nl(src, &mut put),
        Encoding::IQ4_XS => iq4_xs(src, &mut put),
        Encoding::TQ1_0 => tq1_0(src, &mut put),
        Encoding::TQ2_0 => tq2_0(src, &mut put),
    }
}

type Put<'a> = dyn FnMut(usize, Val) + 'a;

// Block layouts, from `ggml-common.h`. Offsets are in bytes from the block's start.
const HALF: usize = 2;
const QK4: usize = 32;
const QK_K: usize = MAX_BLOCK;
const K_SCALE_SIZE: usize = 12;

/// `Q1_0`: a half `d`, then one bit per element: `+d` when set, `-d` when clear.
fn q1_0(b: &[u8], put: &mut Put<'_>) {
    const QK: usize = 128;
    let d = half_at(b, 0);
    for j in 0..QK {
        let bit = (b[HALF + j / 8] >> (j % 8)) & 1;
        put(j, if bit != 0 { d } else { d.map(Exact::neg) });
    }
}

/// `Q2_0`: a half `d`, then two bits per element `q`: `(q - 1) * d`.
fn q2_0(b: &[u8], put: &mut Put<'_>) {
    const QK: usize = 64;
    let d = half_at(b, 0);
    for j in 0..QK {
        let q = (b[HALF + j / 4] >> ((j % 4) * 2)) & 3;
        put(j, mul(int(q as i64 - 1), d));
    }
}

/// The low and high nibble of byte `j` of a 4-bit block's quants, which hold elements `j` and
/// `j + 16`.
fn nibbles(qs: &[u8], j: usize) -> (i64, i64) {
    ((qs[j] & 0x0f) as i64, (qs[j] >> 4) as i64)
}

fn q4_0(b: &[u8], put: &mut Put<'_>) {
    let d = half_at(b, 0);
    for j in 0..QK4 / 2 {
        let (x0, x1) = nibbles(&b[HALF..], j);
        put(j, mul(int(x0 - 8), d));
        put(j + QK4 / 2, mul(int(x1 - 8), d));
    }
}

fn q4_1(b: &[u8], put: &mut Put<'_>) {
    let (d, m) = (half_at(b, 0), half_at(b, HALF));
    for j in 0..QK4 / 2 {
        let (x0, x1) = nibbles(&b[2 * HALF..], j);
        put(j, add(mul(int(x0), d), m));
        put(j + QK4 / 2, add(mul(int(x1), d), m));
    }
}

/// The fifth bits of a 5-bit block's elements `j` and `j + 16`, already in place (`0x10`).
fn fifth_bits(qh: u32, j: usize) -> (i64, i64) {
    (
        (((qh >> j) << 4) & 0x10) as i64,
        ((qh >> (j + 12)) & 0x10) as i64,
    )
}

fn q5_0(b: &[u8], put: &mut Put<'_>) {
    let d = half_at(b, 0);
    let qh = u32_at(b, HALF);
    for j in 0..QK4 / 2 {
        let (x0, x1) = nibbles(&b[HALF + 4..], j);
        let (h0, h1) = fifth_bits(qh, j);
        put(j, mul(int((x0 | h0) - 16), d));
        put(j + QK4 / 2, mul(int((x1 | h1) - 16), d));
    }
}

fn q5_1(b: &[u8], put: &mut Put<'_>) {
    let (d, m) = (half_at(b, 0), half_at(b, HALF));
    let qh = u32_at(b, 2 * HALF);
    for j in 0..QK4 / 2 {
        let (x0, x1) = nibbles(&b[2 * HALF + 4..], j);
        let (h0, h1) = fifth_bits(qh, j);
        put(j, add(mul(int(x0 | h0), d), m));
        put(j + QK4 / 2, add(mul(int(x1 | h1), d), m));
    }
}

/// Elements in a `Q4_0` or `Q8_0` block.
pub const SCALED_BLOCK: usize = QK4;

/// A `Q4_0` or `Q8_0` block as integers (ADR-282): element `j` is exactly `k[j] * m * 2^e`, the
/// value [`decode_block`] rounds to a single (it needs no rounding: `|k * m|` is below 2^18).
/// Returns `(m, e)`, `m` signed; `None` for any other encoding or a non-finite scale.
pub fn scaled_ints(enc: Encoding, b: &[u8], k: &mut [i8; SCALED_BLOCK]) -> Option<(i64, i32)> {
    match enc {
        Encoding::Q4_0 => {
            for j in 0..QK4 / 2 {
                let (x0, x1) = nibbles(&b[HALF..], j);
                (k[j], k[j + QK4 / 2]) = ((x0 - 8) as i8, (x1 - 8) as i8);
            }
        }
        Encoding::Q8_0 => {
            for (kj, &q) in k.iter_mut().zip(&b[HALF..HALF + QK4]) {
                *kj = q as i8;
            }
        }
        _ => return None,
    }
    let d = half_at(b, 0)?;
    Some((d.m as i64, d.e))
}

fn q8_0(b: &[u8], put: &mut Put<'_>) {
    let d = half_at(b, 0);
    for j in 0..QK4 {
        put(j, mul(int(b[HALF + j] as i8 as i64), d));
    }
}

/// `MXFP4`: an E8M0 exponent, then 4-bit E2M1 codes looked up (doubled) in `kvalues_fp4`.
fn mxfp4(b: &[u8], put: &mut Put<'_>) {
    let d = e8m0_half(b[0]);
    for j in 0..QK4 / 2 {
        let q = b[1 + j];
        put(j, mul(int(KVALUES_FP4[(q & 0x0f) as usize] as i64), d));
        put(
            j + QK4 / 2,
            mul(int(KVALUES_FP4[(q >> 4) as usize] as i64), d),
        );
    }
}

/// `NVFP4`: four UE4M3 scales, one per sixteen elements, then 4-bit E2M1 codes.
fn nvfp4(b: &[u8], put: &mut Put<'_>) {
    const SUB: usize = 16;
    const SUBS: usize = 4;
    for s in 0..SUBS {
        let d = ue4m3(b[s]);
        for j in 0..SUB / 2 {
            let q = b[SUBS + s * (SUB / 2) + j];
            put(
                s * SUB + j,
                mul(int(KVALUES_FP4[(q & 0x0f) as usize] as i64), d),
            );
            put(
                s * SUB + j + SUB / 2,
                mul(int(KVALUES_FP4[(q >> 4) as usize] as i64), d),
            );
        }
    }
}

/// `Q2_K`: sixteen 4-bit scale/min pairs, 2-bit quants, then the half scales `d` and `dmin`.
fn q2_k(b: &[u8], put: &mut Put<'_>) {
    const SCALES: usize = 0;
    const QS: usize = QK_K / 16;
    const D: usize = QS + QK_K / 4;
    let (d, min) = (half_at(b, D), half_at(b, D + HALF));
    let mut y = 0;
    let mut is = 0;
    for n in 0..QK_K / 128 {
        let q = &b[QS + 32 * n..];
        for j in 0..4 {
            let shift = 2 * j;
            for half_of in 0..2 {
                let sc = b[SCALES + is];
                is += 1;
                let dl = mul(d, int((sc & 0xf) as i64));
                let ml = mul(min, int((sc >> 4) as i64));
                for l in 0..16 {
                    let q2 = ((q[l + 16 * half_of] >> shift) & 3) as i64;
                    put(y, add(mul(dl, int(q2)), ml.map(Exact::neg)));
                    y += 1;
                }
            }
        }
    }
}

/// `Q3_K`: high-bit mask, 2-bit quants, twelve bytes of packed 6-bit scales, the half `d`.
fn q3_k(b: &[u8], put: &mut Put<'_>) {
    const HMASK: usize = 0;
    const QS: usize = QK_K / 8;
    const SCALES: usize = QS + QK_K / 4;
    const D: usize = SCALES + K_SCALE_SIZE;
    const KMASK1: u32 = 0x0303_0303;
    const KMASK2: u32 = 0x0f0f_0f0f;
    let d_all = half_at(b, D);
    let (a0, a1, tmp) = (
        u32_at(b, SCALES),
        u32_at(b, SCALES + 4),
        u32_at(b, SCALES + 8),
    );
    let aux = [
        (a0 & KMASK2) | (((tmp) & KMASK1) << 4),
        (a1 & KMASK2) | (((tmp >> 2) & KMASK1) << 4),
        ((a0 >> 4) & KMASK2) | (((tmp >> 4) & KMASK1) << 4),
        ((a1 >> 4) & KMASK2) | (((tmp >> 6) & KMASK1) << 4),
    ];
    let scale = |i: usize| (aux[i / 4] >> (8 * (i % 4))) as u8 as i8 as i64;
    let (mut y, mut is, mut m) = (0, 0, 1u8);
    for n in 0..QK_K / 128 {
        let q = &b[QS + 32 * n..];
        for j in 0..4 {
            let shift = 2 * j;
            for half_of in 0..2 {
                let dl = mul(d_all, int(scale(is) - 32));
                is += 1;
                for l in 0..16 {
                    let at = l + 16 * half_of;
                    let low = ((q[at] >> shift) & 3) as i64;
                    let high = if b[HMASK + at] & m != 0 { 0 } else { 4 };
                    put(y, mul(dl, int(low - high)));
                    y += 1;
                }
            }
            m <<= 1;
        }
    }
}

/// ggml's `get_scale_min_k4`: the 6-bit scale and min of sub-block `j` of a 4- or 5-bit
/// K-quant.
fn scale_min_k4(j: usize, q: &[u8]) -> (i64, i64) {
    if j < 4 {
        ((q[j] & 63) as i64, (q[j + 4] & 63) as i64)
    } else {
        (
            ((q[j + 4] & 0xf) | ((q[j - 4] >> 6) << 4)) as i64,
            ((q[j + 4] >> 4) | ((q[j] >> 6) << 4)) as i64,
        )
    }
}

/// The 4- and 5-bit K-quants: sub-block `j`'s elements are `d * sc * q - dmin * m`, with `q`
/// from `quant(sub_block_pair, l, high)`.
fn k_scaled(b: &[u8], put: &mut Put<'_>, quant: impl Fn(usize, usize, bool) -> i64) {
    const SCALES: usize = 2 * HALF;
    let (d, min) = (half_at(b, 0), half_at(b, HALF));
    let mut y = 0;
    for pair in 0..QK_K / 64 {
        for (k, high) in [(0, false), (1, true)] {
            let (sc, m) = scale_min_k4(2 * pair + k, &b[SCALES..]);
            let (dl, ml) = (mul(d, int(sc)), mul(min, int(m)));
            for l in 0..32 {
                put(
                    y,
                    add(mul(dl, int(quant(pair, l, high))), ml.map(Exact::neg)),
                );
                y += 1;
            }
        }
    }
}

fn q4_k(b: &[u8], put: &mut Put<'_>) {
    const QS: usize = 2 * HALF + K_SCALE_SIZE;
    k_scaled(b, put, |pair, l, high| {
        let q = b[QS + 32 * pair + l];
        (if high { q >> 4 } else { q & 0xf }) as i64
    });
}

fn q5_k(b: &[u8], put: &mut Put<'_>) {
    const QH: usize = 2 * HALF + K_SCALE_SIZE;
    const QS: usize = QH + QK_K / 8;
    k_scaled(b, put, |pair, l, high| {
        let q = b[QS + 32 * pair + l];
        let bit = 1u8 << (2 * pair + high as usize);
        let low = if high { q >> 4 } else { q & 0xf } as i64;
        low + if b[QH + l] & bit != 0 { 16 } else { 0 }
    });
}

/// `Q6_K`: low 4 bits, high 2 bits, sixteen signed 8-bit scales, the half `d`:
/// `d * scale * (q - 32)`.
fn q6_k(b: &[u8], put: &mut Put<'_>) {
    const QL: usize = 0;
    const QH: usize = QK_K / 2;
    const SC: usize = QH + QK_K / 4;
    const D: usize = SC + QK_K / 16;
    let d = half_at(b, D);
    for n in 0..QK_K / 128 {
        let (ql, qh, sc) = (&b[QL + 64 * n..], &b[QH + 32 * n..], &b[SC + 8 * n..]);
        for l in 0..32 {
            let is = l / 16;
            let parts = [
                (ql[l] & 0xf, qh[l] & 3),
                (ql[l + 32] & 0xf, (qh[l] >> 2) & 3),
                (ql[l] >> 4, (qh[l] >> 4) & 3),
                (ql[l + 32] >> 4, (qh[l] >> 6) & 3),
            ];
            for (k, (low, high)) in parts.into_iter().enumerate() {
                let q = (low | high << 4) as i64 - 32;
                let s = sc[is + 2 * k] as i8 as i64;
                put(128 * n + 32 * k + l, mul(mul(d, int(s)), int(q)));
            }
        }
    }
}

/// `d * (0.5 + s) * 0.25`, the i-quants' sub-block scale, as `d * (2s + 1) / 8`.
fn iq2_scale(d: Val, s: u32) -> Val {
    mul(d, Some(Exact::int(2 * s as i64 + 1).mul(Exact::pow2(-3))))
}

/// Eight elements of a 2-bit i-quant: `db * grid[j] * sign`.
fn iq2_eight(put: &mut Put<'_>, y: usize, db: Val, entry: u64, signs: u8) {
    for j in 0..8 {
        put(
            y + j,
            mul(
                mul(db, int(grid_byte(entry, j) as i64)),
                int(sign_of(signs, j)),
            ),
        );
    }
}

fn iq2_xxs(b: &[u8], put: &mut Put<'_>) {
    let d = half_at(b, 0);
    for ib32 in 0..QK_K / 32 {
        let at = HALF + 8 * ib32;
        let (grid_idx, aux1) = (&b[at..at + 4], u32_at(b, at + 4));
        let db = iq2_scale(d, aux1 >> 28);
        for l in 0..4 {
            let signs = KSIGNS_IQ2XS[((aux1 >> (7 * l)) & 127) as usize];
            iq2_eight(
                put,
                32 * ib32 + 8 * l,
                db,
                IQ2XXS_GRID[grid_idx[l] as usize],
                signs,
            );
        }
    }
}

fn iq2_xs(b: &[u8], put: &mut Put<'_>) {
    const SCALES: usize = HALF + QK_K / 4;
    let d = half_at(b, 0);
    for ib32 in 0..QK_K / 32 {
        let s = b[SCALES + ib32];
        let db = [
            iq2_scale(d, (s & 0xf) as u32),
            iq2_scale(d, (s >> 4) as u32),
        ];
        for l in 0..4 {
            let q = u16_at(b, HALF + 2 * (4 * ib32 + l));
            let signs = KSIGNS_IQ2XS[(q >> 9) as usize];
            iq2_eight(
                put,
                32 * ib32 + 8 * l,
                db[l / 2],
                IQ2XS_GRID[(q & 511) as usize],
                signs,
            );
        }
    }
}

fn iq2_s(b: &[u8], put: &mut Put<'_>) {
    const QS: usize = HALF;
    const SIGNS: usize = QS + QK_K / 8;
    const QH: usize = QS + QK_K / 4;
    const SCALES: usize = QH + QK_K / 32;
    let d = half_at(b, 0);
    for ib32 in 0..QK_K / 32 {
        let s = b[SCALES + ib32];
        let db = [
            iq2_scale(d, (s & 0xf) as u32),
            iq2_scale(d, (s >> 4) as u32),
        ];
        for l in 0..4 {
            let idx =
                b[QS + 4 * ib32 + l] as usize | ((b[QH + ib32] as usize) << (8 - 2 * l)) & 0x300;
            let signs = b[SIGNS + 4 * ib32 + l];
            iq2_eight(put, 32 * ib32 + 8 * l, db[l / 2], IQ2S_GRID[idx], signs);
        }
    }
}

/// Four elements of a 3-bit i-quant from one grid word, signed by bits `first..first + 4`.
fn iq3_four(put: &mut Put<'_>, y: usize, db: Val, entry: u32, signs: u8, first: usize) {
    for j in 0..4 {
        put(
            y + j,
            mul(
                mul(db, int(grid_byte(entry as u64, j) as i64)),
                int(sign_of(signs, first + j)),
            ),
        );
    }
}

fn iq3_xxs(b: &[u8], put: &mut Put<'_>) {
    const QS: usize = HALF;
    const SCALES_AND_SIGNS: usize = QS + QK_K / 4;
    let d = half_at(b, 0);
    for ib32 in 0..QK_K / 32 {
        let aux = u32_at(b, SCALES_AND_SIGNS + 4 * ib32);
        // d * (0.5 + s) * 0.5 = d * (2s + 1) / 4
        let db = mul(
            d,
            Some(Exact::int(2 * (aux >> 28) as i64 + 1).mul(Exact::pow2(-2))),
        );
        let qs = &b[QS + 8 * ib32..];
        for l in 0..4 {
            let signs = KSIGNS_IQ2XS[((aux >> (7 * l)) & 127) as usize];
            let y = 32 * ib32 + 8 * l;
            iq3_four(put, y, db, IQ3XXS_GRID[qs[2 * l] as usize], signs, 0);
            iq3_four(
                put,
                y + 4,
                db,
                IQ3XXS_GRID[qs[2 * l + 1] as usize],
                signs,
                4,
            );
        }
    }
}

fn iq3_s(b: &[u8], put: &mut Put<'_>) {
    const QS: usize = HALF;
    const QH: usize = QS + QK_K / 4;
    const SIGNS: usize = QH + QK_K / 32;
    const SCALES: usize = SIGNS + QK_K / 8;
    let d = half_at(b, 0);
    for ib32 in 0..QK_K / 32 {
        let s = b[SCALES + ib32 / 2];
        let nib = if ib32 % 2 == 0 { s & 0xf } else { s >> 4 };
        let db = mul(d, int(1 + 2 * nib as i64));
        let (qs, qh) = (&b[QS + 8 * ib32..], b[QH + ib32] as usize);
        for l in 0..4 {
            let g1 = qs[2 * l] as usize | ((qh << (8 - 2 * l)) & 256);
            let g2 = qs[2 * l + 1] as usize | ((qh << (7 - 2 * l)) & 256);
            let signs = b[SIGNS + 4 * ib32 + l];
            let y = 32 * ib32 + 8 * l;
            iq3_four(put, y, db, IQ3S_GRID[g1], signs, 0);
            iq3_four(put, y + 4, db, IQ3S_GRID[g2], signs, 4);
        }
    }
}

/// `IQ1S_DELTA` and `IQ1M_DELTA`, 0.125.
const IQ1_DELTA_EXP: i32 = -3;

/// Eight elements of a 1-bit i-quant: `dl * (grid[j] + delta)`, the grid's bytes signed.
fn iq1_eight(put: &mut Put<'_>, y: usize, dl: Val, entry: u64, negative_delta: bool) {
    let delta = Exact::pow2(IQ1_DELTA_EXP);
    let delta = if negative_delta { delta.neg() } else { delta };
    for j in 0..8 {
        let g = Exact::int(grid_byte(entry, j) as i8 as i64);
        put(y + j, mul(dl, Some(g.add(delta))));
    }
}

fn iq1_s(b: &[u8], put: &mut Put<'_>) {
    const QS: usize = HALF;
    const QH: usize = QS + QK_K / 8;
    let d = half_at(b, 0);
    for ib in 0..QK_K / 32 {
        let qh = u16_at(b, QH + 2 * ib);
        let dl = mul(d, int(2 * ((qh >> 12) & 7) as i64 + 1));
        for l in 0..4 {
            let idx = b[QS + 4 * ib + l] as usize | (((qh >> (3 * l)) & 7) as usize) << 8;
            iq1_eight(put, 32 * ib + 8 * l, dl, IQ1S_GRID[idx], qh & 0x8000 != 0);
        }
    }
}

fn iq1_m(b: &[u8], put: &mut Put<'_>) {
    const QS: usize = 0;
    const QH: usize = QK_K / 8;
    const SCALES: usize = QH + QK_K / 16;
    let sc = |i: usize| u16_at(b, SCALES + 2 * i);
    let scale =
        (sc(0) >> 12) | ((sc(1) >> 8) & 0x00f0) | ((sc(2) >> 4) & 0x0f00) | (sc(3) & 0xf000);
    let d = half(scale);
    for ib in 0..QK_K / 32 {
        let s = sc(ib / 2) >> (6 * (ib % 2));
        let dl = [
            mul(d, int(2 * (s & 7) as i64 + 1)),
            mul(d, int(2 * ((s >> 3) & 7) as i64 + 1)),
        ];
        let (qs, qh) = (&b[QS + 4 * ib..], &b[QH + 2 * ib..]);
        let idx = [
            qs[0] as usize | ((qh[0] as usize) << 8) & 0x700,
            qs[1] as usize | ((qh[0] as usize) << 4) & 0x700,
            qs[2] as usize | ((qh[1] as usize) << 8) & 0x700,
            qs[3] as usize | ((qh[1] as usize) << 4) & 0x700,
        ];
        let negative = [
            qh[0] & 0x08 != 0,
            qh[0] & 0x80 != 0,
            qh[1] & 0x08 != 0,
            qh[1] & 0x80 != 0,
        ];
        for l in 0..4 {
            iq1_eight(
                put,
                32 * ib + 8 * l,
                dl[l / 2],
                IQ1S_GRID[idx[l]],
                negative[l],
            );
        }
    }
}

fn iq4_nl(b: &[u8], put: &mut Put<'_>) {
    let d = half_at(b, 0);
    for j in 0..QK4 / 2 {
        let q = b[HALF + j];
        put(j, mul(d, int(KVALUES_IQ4NL[(q & 0xf) as usize] as i64)));
        put(
            j + QK4 / 2,
            mul(d, int(KVALUES_IQ4NL[(q >> 4) as usize] as i64)),
        );
    }
}

fn iq4_xs(b: &[u8], put: &mut Put<'_>) {
    const SCALES_H: usize = HALF;
    const SCALES_L: usize = SCALES_H + 2;
    const QS: usize = SCALES_L + QK_K / 64;
    let d = half_at(b, 0);
    let scales_h = u16_at(b, SCALES_H);
    for ib in 0..QK_K / 32 {
        let ls = ((b[SCALES_L + ib / 2] >> (4 * (ib % 2))) & 0xf) as i64
            | (((scales_h >> (2 * ib)) & 3) as i64) << 4;
        let dl = mul(d, int(ls - 32));
        for j in 0..16 {
            let q = b[QS + 16 * ib + j];
            put(
                32 * ib + j,
                mul(dl, int(KVALUES_IQ4NL[(q & 0xf) as usize] as i64)),
            );
            put(
                32 * ib + j + 16,
                mul(dl, int(KVALUES_IQ4NL[(q >> 4) as usize] as i64)),
            );
        }
    }
}

/// One base-3 digit of a `TQ1_0` byte: ggml multiplies by `3^n` in a byte (wrapping), then
/// takes the top of `q * 3`.
fn trit(byte: u8, n: usize) -> i64 {
    const POW3: [u8; 5] = [1, 3, 9, 27, 81];
    let q = byte.wrapping_mul(POW3[n]);
    (((q as u16) * 3) >> 8) as i64
}

fn tq1_0(b: &[u8], put: &mut Put<'_>) {
    const QS_BYTES: usize = (QK_K - 4 * QK_K / 64) / 5;
    const QH: usize = QS_BYTES;
    const QH_BYTES: usize = QK_K / 64;
    const D: usize = QH + QH_BYTES;
    let d = half_at(b, D);
    let mut y = 0;
    let mut emit = |byte: u8, n: usize| {
        put(y, mul(int(trit(byte, n) - 1), d));
        y += 1;
    };
    let whole = QS_BYTES - QS_BYTES % 32;
    for j in (0..whole).step_by(32) {
        for n in 0..5 {
            for m in 0..32 {
                emit(b[j + m], n);
            }
        }
    }
    for j in (whole..QS_BYTES).step_by(16) {
        for n in 0..5 {
            for m in 0..16 {
                emit(b[j + m], n);
            }
        }
    }
    for n in 0..4 {
        for j in 0..QH_BYTES {
            emit(b[QH + j], n);
        }
    }
}

fn tq2_0(b: &[u8], put: &mut Put<'_>) {
    const QS_BYTES: usize = QK_K / 4;
    let d = half_at(b, QS_BYTES);
    let mut y = 0;
    for j in (0..QS_BYTES).step_by(32) {
        for l in 0..4 {
            for m in 0..32 {
                let q = ((b[j + m] >> (2 * l)) & 3) as i64;
                put(y, mul(int(q - 1), d));
                y += 1;
            }
        }
    }
}
