//! Fixed-point arithmetic for the inference engine (ADR-273).
//!
//! The kernels use no floating point: aarch64 is built soft-float, and nothing proves that
//! floating-point or vector state survives a trap. A transformer needs `exp`, `sin`, `cos` and a square root all the same, so they are
//! here as integer functions over Q30 (30 fractional bits in an `i64`). Integer arithmetic has
//! one answer on every CPU, which is what lets the same prompt produce the same tokens on
//! aarch64, x86-64, RISC-V and the host — the property the engine's gates pin.
//!
//! Model files carry IEEE-754 single-precision weights; [`f32_bits_to_fixed`] reads the bit
//! pattern with shifts alone, so a weight is converted without a floating-point instruction.

/// Fractional bits of the format every function here speaks.
pub const Q30: u32 = 30;
/// 1.0 in Q30.
pub const ONE_Q30: i64 = 1 << Q30;
/// ln 2 in Q30, rounded to nearest.
pub const LN2_Q30: i64 = 744_261_118;
/// pi/2 in Q30, rounded to nearest. [`TWO_PI_Q30`] is exactly four of these, so reducing an
/// angle by one and then by the other never lands outside a quadrant.
pub const HALF_PI_Q30: i64 = 1_686_629_713;
/// 2 pi in Q30.
pub const TWO_PI_Q30: i64 = 4 * HALF_PI_Q30;

/// Terms of the Taylor series `exp(-r)` is summed to. For r < ln 2 the first term dropped is
/// below ln2^13 / 13!, about 1.4e-12: under the 9.3e-10 a Q30 unit is worth.
const EXP_TERMS: i64 = 12;
/// Terms of the sine and cosine series. For t < pi/2 the first term dropped from the sine is
/// below (pi/2)^19 / 19!, about 4.4e-14.
const TRIG_TERMS: i64 = 8;
/// `exp(-x)` is below half a Q30 unit once x passes 31 ln 2; the answer from there is zero.
const EXP_UNDERFLOW_HALVINGS: i64 = 31;

/// Exponent field of an IEEE-754 single that marks an infinity or a NaN.
const F32_EXP_SPECIAL: u32 = 0xff;
/// A single's value is `mantissa * 2^(exponent - F32_EXP_BIAS_TO_INTEGER)` once the hidden
/// bit is restored: the 127 bias plus the 23 mantissa bits.
const F32_EXP_BIAS_TO_INTEGER: i32 = 150;
const F32_MANTISSA_MASK: u32 = 0x7f_ffff;
const F32_HIDDEN_BIT: u32 = 0x80_0000;
/// A 24-bit mantissa shifted left this far still fits an `i64` with room to negate.
const F32_MAX_LEFT_SHIFT: i32 = 38;
/// A 24-bit mantissa shifted right this far rounds to zero.
const F32_MAX_RIGHT_SHIFT: i32 = 25;

/// Exponent field of an IEEE-754 half that marks an infinity or a NaN.
const F16_EXP_SPECIAL: u16 = 0x1f;
const F16_MANTISSA_BITS: u32 = 10;
const F16_MANTISSA_MASK: u16 = 0x3ff;
const F16_HIDDEN_BIT: i64 = 0x400;
const F16_SIGN_BIT: u16 = 0x8000;
/// A normal half's value is `mantissa * 2^(exponent - F16_EXP_BIAS_TO_INTEGER)` once the
/// hidden bit is restored: the 15 bias plus the 10 mantissa bits.
const F16_EXP_BIAS_TO_INTEGER: i32 = 25;
/// A subnormal half's value is `mantissa * 2^F16_SUBNORMAL_EXPONENT`.
const F16_SUBNORMAL_EXPONENT: i32 = -24;
/// Fractional bits at which every finite half is a whole number: the smallest is 2^-24.
pub const F16_EXACT_FRAC: u32 = 24;
/// Most fractional bits [`f16_bits_to_fixed`] is asked for: the largest half shifted this far
/// still fits an `i64` with room to negate and to multiply by a byte.
pub const F16_MAX_FRAC: u32 = 32;
/// A right shift this long leaves nothing of an `i64` magnitude.
const I64_MAX_RIGHT_SHIFT: i32 = 63;

/// `mag * 2^shift` for a magnitude `mag >= 0`, rounded to nearest with a tie going up: the
/// rounding [`f32_bits_to_fixed`] applies to a magnitude.
pub fn shift_round(mag: i64, shift: i32) -> i64 {
    if shift >= 0 {
        mag << shift
    } else if -shift >= I64_MAX_RIGHT_SHIFT {
        0
    } else {
        (mag + (1 << (-shift - 1))) >> -shift
    }
}

/// The value of an IEEE-754 half, given as its bit pattern, in fixed point with `frac`
/// fractional bits (at most [`F16_MAX_FRAC`]), rounded as [`f32_bits_to_fixed`] rounds the
/// same value. At [`F16_EXACT_FRAC`] or more nothing is rounded. `None` for an infinity or a
/// NaN.
pub fn f16_bits_to_fixed(bits: u16, frac: u32) -> Option<i64> {
    let exp = (bits >> F16_MANTISSA_BITS) & F16_EXP_SPECIAL;
    if exp == F16_EXP_SPECIAL {
        return None;
    }
    let mant = (bits & F16_MANTISSA_MASK) as i64;
    let (mant, exponent) = if exp == 0 {
        (mant, F16_SUBNORMAL_EXPONENT)
    } else {
        (mant | F16_HIDDEN_BIT, exp as i32 - F16_EXP_BIAS_TO_INTEGER)
    };
    let mag = shift_round(mant, exponent + frac as i32);
    Some(if bits & F16_SIGN_BIT != 0 { -mag } else { mag })
}

/// `exp(-mag)` in Q30, for a magnitude `mag >= 0` in Q30. A negative `mag` is treated as zero.
///
/// The argument is split as `k ln 2 + r` with `0 <= r < ln 2`; the series handles `r` and the
/// halvings are a shift.
pub fn exp_neg_q30(mag: i64) -> i64 {
    if mag <= 0 {
        return ONE_Q30;
    }
    let k = mag / LN2_Q30;
    if k >= EXP_UNDERFLOW_HALVINGS {
        return 0;
    }
    let r = mag - k * LN2_Q30;
    // Horner form of 1 - r(1 - r/2(1 - r/3(...))). r and e are both below 2^30, so the
    // product stays below 2^60.
    let mut e = ONE_Q30;
    let mut n = EXP_TERMS;
    while n >= 1 {
        e = ONE_Q30 - ((r * e) >> Q30) / n;
        n -= 1;
    }
    e >> k
}

/// `(sin, cos)` in Q30 of an angle `angle >= 0` in Q30 radians. A negative angle is treated
/// as zero; the engine only ever asks for position times frequency.
pub fn sin_cos_q30(angle: i64) -> (i64, i64) {
    let a = angle.max(0) % TWO_PI_Q30;
    let quadrant = a / HALF_PI_Q30;
    let t = a - quadrant * HALF_PI_Q30;
    // t < 1.5708 * 2^30, so t*t < 2^62.
    let t2 = (t * t) >> Q30;
    let mut s = ONE_Q30;
    let mut c = ONE_Q30;
    let mut n = TRIG_TERMS;
    while n >= 1 {
        s = ONE_Q30 - ((t2 * s) >> Q30) / ((2 * n) * (2 * n + 1));
        c = ONE_Q30 - ((t2 * c) >> Q30) / ((2 * n - 1) * (2 * n));
        n -= 1;
    }
    let s = (t * s) >> Q30;
    match quadrant {
        0 => (s, c),
        1 => (c, -s),
        2 => (-s, -c),
        _ => (-c, s),
    }
}

/// Floor of the square root of `n`.
pub fn isqrt_u64(n: u64) -> u64 {
    let mut rem = n;
    let mut root = 0u64;
    // The highest power of four at or below n.
    let mut bit = 1u64 << (u64::BITS - 2);
    while bit > rem {
        bit >>= 2;
    }
    while bit != 0 {
        if rem >= root + bit {
            rem -= root + bit;
            root = (root >> 1) + bit;
        } else {
            root >>= 1;
        }
        bit >>= 2;
    }
    root
}

/// The value of an IEEE-754 single, given as its bit pattern, in fixed point with `frac`
/// fractional bits, rounded to nearest. `None` for an infinity or a NaN: a model that carries
/// one is refused, not approximated. Subnormals are below every format the engine uses and
/// read as zero. A value too large for the format saturates at `i64::MAX` in magnitude, which
/// the caller's own range check then refuses.
pub fn f32_bits_to_fixed(bits: u32, frac: u32) -> Option<i64> {
    let exp = (bits >> 23) & F32_EXP_SPECIAL;
    if exp == F32_EXP_SPECIAL {
        return None;
    }
    if exp == 0 {
        return Some(0);
    }
    let mant = ((bits & F32_MANTISSA_MASK) | F32_HIDDEN_BIT) as i64;
    let shift = exp as i32 - F32_EXP_BIAS_TO_INTEGER + frac as i32;
    let mag = if shift >= 0 {
        if shift > F32_MAX_LEFT_SHIFT {
            i64::MAX
        } else {
            mant << shift
        }
    } else if -shift >= F32_MAX_RIGHT_SHIFT {
        0
    } else {
        (mant + (1 << (-shift - 1))) >> -shift
    };
    Some(if bits >> 31 == 1 { -mag } else { mag })
}

/// A key that orders finite singles the way their values order, computed from the bit
/// pattern. IEEE-754 is sign-magnitude, so the magnitude bits order positives directly and
/// negatives in reverse.
pub fn f32_bits_order_key(bits: u32) -> i64 {
    let mag = (bits & 0x7fff_ffff) as i64;
    if bits >> 31 == 1 {
        -mag
    } else {
        mag
    }
}

/// The IEEE-754 single whose value is `v / 2^frac`, as its bit pattern — the inverse of
/// [`f32_bits_to_fixed`], for building model fixtures without a floating-point instruction.
/// Exact for magnitudes below 2^24; larger ones are truncated toward zero.
pub fn fixed_to_f32_bits(v: i32, frac: u32) -> u32 {
    if v == 0 {
        return 0;
    }
    let mag = v.unsigned_abs();
    let msb = u32::BITS - 1 - mag.leading_zeros();
    let mantissa_bits = F32_HIDDEN_BIT.trailing_zeros();
    let mantissa = if msb <= mantissa_bits {
        mag << (mantissa_bits - msb)
    } else {
        mag >> (msb - mantissa_bits)
    };
    let exp = (F32_EXP_BIAS_TO_INTEGER - mantissa_bits as i32 + msb as i32 - frac as i32) as u32;
    ((v < 0) as u32) << 31 | exp << mantissa_bits | (mantissa & F32_MANTISSA_MASK)
}
