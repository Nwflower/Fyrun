//! Exact ARMv8-A architectural `FPRecipEstimate` and `FPRSqrtEstimate` (F16 / F32 / F64).
use super::softfloat::{DZC, Format, IXC, OFC, UFC};

/// ARM ARM `RecipEstimate(a)` for `a` in `256..=511` -> 9-bit result in `256..=511`.
fn recip_estimate_u32(a: u32) -> u32 {
    let a2 = a * 2 + 1;
    let b = (1u32 << 19) / a2;
    b.div_ceil(2)
}

/// ARM ARM `RecipSqrtEstimate(a)` for `a` in `128..=511` -> 9-bit result in `256..=511`.
fn recip_sqrt_estimate_u32(a: u32) -> u32 {
    let scaled = if a < 256 {
        u64::from(a * 2 + 1)
    } else {
        u64::from(((a >> 1) * 2 + 1) * 2)
    };
    // Largest integer b such that scaled * b^2 < 2^28.
    let q = ((1u64 << 28) - 1) / scaled;
    let mut b = q.isqrt();
    while scaled * (b + 1) * (b + 1) < (1u64 << 28) {
        b += 1;
    }
    while scaled * b * b >= (1u64 << 28) {
        b -= 1;
    }
    b.div_ceil(2) as u32
}

/// Normalize a finite nonzero IEEE-754 value `x` into `(sign, unbiased_exp, norm_frac)`
/// where `norm_frac` is left-aligned in the low `f.frac` bits (with implicit leading 1 above it).
fn normalize_finite(f: Format, x: u64) -> (u64, i32, u64) {
    let s = x & f.sign;
    let raw_exp = ((x & f.inf) >> f.frac) as i32;
    let unit = 1u64 << f.frac;
    let frac_mask = unit - 1;
    let frac = x & frac_mask;
    if raw_exp != 0 {
        (s, raw_exp - f.bias, frac)
    } else {
        // Subnormal: shift left until bit `f.frac` is set.
        let mut sig = frac;
        let mut exp = 1 - f.bias;
        while sig < unit {
            sig <<= 1;
            exp -= 1;
        }
        (s, exp, sig & frac_mask)
    }
}

/// Exact ARM ARM `FPRecipEstimate` for F16, F32, and F64.
pub(super) fn fp_recip_est(f: Format, x: u64, flags: &mut u32) -> u64 {
    let x = f.flush(x, flags);
    if let Some(n) = f.propagate(&[x], flags) {
        return n;
    }
    let (abs, s) = (x & !f.sign, x & f.sign);
    if abs == 0 {
        *flags |= DZC;
        return s | f.inf;
    }
    if abs == f.inf {
        return s;
    }
    let (s, exp, norm_frac) = normalize_finite(f, x);
    let result_exp = -1 - exp;
    if result_exp > f.bias {
        *flags |= OFC | IXC;
        let to_inf = f.mode == 0 || f.mode == if s != 0 { 2 } else { 1 };
        return s | (f.inf - u64::from(!to_inf));
    }
    // Top 8 fraction bits -> a in 256..=511.
    let top8 = (norm_frac >> (f.frac - 8)) as u32;
    let est = u64::from(recip_estimate_u32(256 + top8)); // 256..=511 (9 bits, leading 1 at bit 8)
    let min_exp = 1 - f.bias;
    if result_exp < min_exp {
        // Underflow to subnormal (result_exp is min_exp - 1 or min_exp - 2).
        if f.fz {
            *flags |= UFC;
            return s;
        }
        let shift_right = (min_exp - result_exp) as u8; // 1 or 2
        // Place 9-bit `est` (bit 8 = 2^-1 for shift_right=1, bit 8 = 2^-2 for shift_right=2).
        let mant = if f.frac >= 8 + shift_right {
            est << (f.frac - 8 - shift_right)
        } else {
            est >> (8 + shift_right - f.frac)
        };
        return s | mant;
    }
    let biased = (result_exp + f.bias) as u64;
    let mant = (est & 0xff) << (f.frac - 8);
    s | (biased << f.frac) | mant
}

/// Exact ARM ARM `FPRSqrtEstimate` for F16, F32, and F64.
pub(super) fn fp_rsqrt_est(f: Format, x: u64, flags: &mut u32) -> u64 {
    let x = f.flush(x, flags);
    if let Some(n) = f.propagate(&[x], flags) {
        return n;
    }
    let (abs, s) = (x & !f.sign, x & f.sign);
    if abs == 0 {
        *flags |= DZC;
        return s | f.inf;
    }
    if s != 0 {
        return f.invalid(flags);
    }
    if abs == f.inf {
        return 0;
    }
    let (_, exp, norm_frac) = normalize_finite(f, x);
    let scaled = if (exp & 1) == 0 {
        128 + (norm_frac >> (f.frac - 7)) as u32
    } else {
        256 + (norm_frac >> (f.frac - 8)) as u32
    };
    let est = u64::from(recip_sqrt_estimate_u32(scaled)); // 256..=511
    let result_exp = (-1 - exp).div_euclid(2);
    let biased = (result_exp + f.bias) as u64;
    let mant = (est & 0xff) << (f.frac - 8);
    (biased << f.frac) | mant
}
