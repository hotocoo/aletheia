//! Every weight encoding decoded as ggml decodes it (ADR-280): against blocks ggml itself
//! quantised and decoded, against random bytes ggml decoded, and the exact rounding against the
//! host's own floating point.

use kernel_core::fixmath::{f32_bits_to_fixed, scaled_magnitude};
use kernel_core::ggmlquant::{
    decode_block, nearest_single, scaled_ints, MAX_BLOCK, NAN_BITS, SCALED_BLOCK,
};
use kernel_core::gguf::{Encoding, ENCODINGS};
use kernel_core::infer::W_FRAC;

/// What ggml answered (`docs/evidence/infer002/make_vectors.sh`).
const VECTORS: &str = include_str!("../../docs/evidence/infer002/vectors.txt");
/// The elements each vector holds: a whole number of blocks of every encoding.
const ROW: usize = 256;
/// Vectors per encoding: quantised by ggml, then random bytes.
const QUANTISED: usize = 2;
const RANDOM: usize = 4;

fn bytes(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect()
}

fn decode_row(enc: Encoding, src: &[u8]) -> Vec<u32> {
    let (unit_elems, unit_bytes) = enc.unit();
    let mut out = vec![0u32; ROW];
    let mut block = [0u32; MAX_BLOCK];
    for (i, b) in src.chunks_exact(unit_bytes).enumerate() {
        decode_block(enc, b, &mut block[..unit_elems]);
        out[i * unit_elems..(i + 1) * unit_elems].copy_from_slice(&block[..unit_elems]);
    }
    out
}

/// One single as ggml and as the decoder have it are the same value: equal bits, or zeros of
/// either sign, or NaNs of any payload.
fn same(ggml: u32, ours: u32) -> bool {
    let (g, o) = (f32::from_bits(ggml), f32::from_bits(ours));
    ggml == ours || (g == 0.0 && o == 0.0) || (g.is_nan() && o.is_nan())
}

#[test]
fn every_encoding_ggml_reads_is_in_the_table_once_with_ggmls_name() {
    let names: Vec<&str> = VECTORS
        .lines()
        .filter(|l| !l.starts_with('#'))
        .map(|l| l.split(' ').next().unwrap())
        .collect();
    for &(enc, name, unit_elems, unit_bytes) in ENCODINGS.iter() {
        assert_eq!(Encoding::of(enc.code()), Some(enc));
        assert_eq!(enc.name(), name);
        assert_eq!(enc.unit(), (unit_elems, unit_bytes));
        assert!(unit_elems <= MAX_BLOCK && ROW.is_multiple_of(unit_elems));
        if enc != Encoding::F32 {
            let n = names
                .iter()
                .filter(|n| n.eq_ignore_ascii_case(name))
                .count();
            assert_eq!(n, QUANTISED + RANDOM, "{name}: {n} vectors");
        }
    }
    // Every type ggml decoded is one the engine reads.
    for n in &names {
        assert!(ENCODINGS.iter().any(|e| e.1.eq_ignore_ascii_case(n)), "{n}");
    }
    // ggml's other codes are not weights: its integer types, F64, Q8_1 and Q8_K.
    for code in [9u32, 15, 24, 25, 26, 27, 28, 4, 5, 31, 44, u32::MAX] {
        assert_eq!(Encoding::of(code), None, "{code}");
    }
}

#[test]
fn every_block_decodes_as_ggml_decodes_it() {
    let mut checked = 0usize;
    for line in VECTORS.lines().filter(|l| !l.starts_with('#')) {
        let f: Vec<&str> = line.split(' ').collect();
        let (name, kind, src, want) = (f[0], f[1], bytes(f[2]), bytes(f[3]));
        let enc = ENCODINGS
            .iter()
            .find(|e| e.1.eq_ignore_ascii_case(name))
            .unwrap()
            .0;
        assert_eq!(src.len(), enc.bytes(ROW), "{name}");
        let got = decode_row(enc, &src);
        for (i, (w, &g)) in want.as_chunks::<4>().0.iter().zip(&got).enumerate() {
            let w = u32::from_le_bytes(*w);
            assert!(
                same(w, g),
                "{name} {kind} element {i}: ggml {w:#010x} ({}), decoder {g:#010x} ({})",
                f32::from_bits(w),
                f32::from_bits(g)
            );
            checked += 1;
        }
    }
    assert_eq!(checked, (ENCODINGS.len() - 1) * (QUANTISED + RANDOM) * ROW);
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
}

/// The rounding is the hardware's: `a * b + c` of single-precision operands, rounded once,
/// is what the host's `f32` arithmetic gives when the product is exact. Covers ties, subnormal
/// results, overflow and cancellation.
#[test]
fn rounding_is_the_hardwares() {
    let mut g = Gen(0xA1E7_0280);
    let pick = |g: &mut Gen| -> f32 {
        // A half-precision value: what every scale and min in a block is.
        let bits = g.next() as u16;
        let exp = (bits >> 10) & 0x1f;
        if exp == 0x1f {
            return 1.0;
        }
        let mant = (bits & 0x3ff) as f32;
        let v = if exp == 0 {
            mant * 2f32.powi(-24)
        } else {
            (1024.0 + mant) * 2f32.powi(exp as i32 - 25)
        };
        if bits & 0x8000 != 0 {
            -v
        } else {
            v
        }
    };
    for _ in 0..2_000_000 {
        let (d, m) = (pick(&mut g), pick(&mut g));
        let q = (g.next() % 4096) as i64 - 2048;
        // d * q is exact in a single (11 + 12 bits); the sum is rounded once.
        let want = (d * q as f32) + m;
        let (dm, de) = exact(d);
        let (mm, me) = exact(m);
        let e = if mm == 0 {
            de
        } else if dm == 0 {
            me
        } else {
            de.min(me)
        };
        let shifted = |m: i128, from: i32| if m == 0 { 0 } else { m << (from - e) };
        let sum = shifted(dm * q as i128, de) + shifted(mm, me);
        let got = nearest_single(sum, e);
        assert!(
            same(want.to_bits(), got),
            "{d} * {q} + {m}: {want} vs {}",
            f32::from_bits(got)
        );
    }
    // Too large is an infinity; too small rounds through the subnormals to zero.
    assert_eq!(nearest_single(1, 128), f32::INFINITY.to_bits());
    assert_eq!(nearest_single(-1, 128), f32::NEG_INFINITY.to_bits());
    assert_eq!(nearest_single(1, -149), 1);
    assert_eq!(nearest_single(1, -150), 0);
    assert_eq!(nearest_single(3, -151), 1);
    assert!(f32::from_bits(NAN_BITS).is_nan());
}

/// A finite single as `m * 2^e`.
fn exact(v: f32) -> (i128, i32) {
    let bits = v.to_bits();
    let field = ((bits >> 23) & 0xff) as i32;
    let mant = (bits & 0x7f_ffff) as i128;
    let (m, e) = if field == 0 {
        (mant, -149)
    } else {
        (mant | 1 << 23, field - 150)
    };
    (if bits >> 31 == 1 { -m } else { m }, e)
}

/// Arbitrary bytes are decoded, never trusted: no block of any encoding panics or overflows
/// (the test profile checks arithmetic), whatever its fields say.
#[test]
fn a_block_of_arbitrary_bytes_never_panics_the_decoder() {
    let mut g = Gen(0x0B10_C4ED);
    let mut out = [0u32; MAX_BLOCK];
    for &(enc, _, unit_elems, unit_bytes) in ENCODINGS.iter() {
        for case in 0..4096 {
            let src: Vec<u8> = (0..unit_bytes)
                .map(|i| match case % 4 {
                    0 => 0xff,
                    1 => 0,
                    _ => (g.next() >> (8 * (i % 8))) as u8,
                })
                .collect();
            decode_block(enc, &src, &mut out[..unit_elems]);
        }
    }
}

/// A `Q4_0` or `Q8_0` block read as integers (ADR-282) is the block decoded: under every half
/// scale there is, each element is exactly `k * m * 2^e`, and its Q20 rounding from those
/// integers is the one its single reads as. A non-finite scale gives no integers, and a single
/// that is NaN.
#[test]
fn a_scaled_block_read_as_integers_is_the_block_decoded() {
    let mut k = [0i8; SCALED_BLOCK];
    let mut singles = [0u32; SCALED_BLOCK];
    for enc in [Encoding::Q4_0, Encoding::Q8_0] {
        let (_, unit_bytes) = enc.unit();
        // Q8_0 sweeps all 256 quants in eight blocks per scale; Q4_0's 16 fit in one.
        let sweeps = if enc == Encoding::Q8_0 { 8 } else { 1 };
        for h in 0..=u16::MAX {
            for s in 0..sweeps {
                let mut b = vec![0u8; unit_bytes];
                b[..2].copy_from_slice(&h.to_le_bytes());
                for (i, q) in b[2..].iter_mut().enumerate() {
                    *q = (s * (unit_bytes - 2) + i) as u8;
                }
                decode_block(enc, &b, &mut singles);
                let Some((m, e)) = scaled_ints(enc, &b, &mut k) else {
                    assert!(singles.iter().all(|&v| v == NAN_BITS), "{enc:?} {h:#06x}");
                    continue;
                };
                for (&kj, &bits) in k.iter().zip(&singles) {
                    let p = m * kj as i64;
                    assert_eq!(f32::from_bits(bits) as f64, p as f64 * 2f64.powi(e));
                    assert_eq!(
                        f32_bits_to_fixed(bits, W_FRAC),
                        Some(p.signum() * scaled_magnitude(p.abs(), e + W_FRAC as i32)),
                        "{enc:?} {h:#06x} k {kj}"
                    );
                }
            }
        }
    }
}
