//! Reference execution for extended AdvSIMD floating-point operations.
use super::fp_ext_decode::{FpCmpCond, FpElemKind, FpExtOp};
use super::recip_est::{fp_recip_est, fp_rsqrt_est};
use super::softfloat::{Finite, Format, IOC, IXC};
use crate::decode::{ones, sign};

fn fp_compare(f: Format, x: u64, y: u64, signal: bool, flags: &mut u32) -> u8 {
    if f.nan(x) || f.nan(y) {
        if signal || f.signaling(x) || f.signaling(y) {
            *flags |= IOC;
        }
        return 3;
    }
    if x == y || (x | y) & (f.sign - 1) == 0 {
        return 6;
    }
    let key = |v: u64| {
        if v & f.sign == 0 {
            v | f.sign
        } else {
            !v & (f.sign - 1)
        }
    };
    if key(x) < key(y) { 8 } else { 2 }
}

pub(super) fn fp_add(f: Format, x: u64, y: u64, flags: &mut u32) -> u64 {
    if let Some(n) = f.propagate(&[x, y], flags) {
        return n;
    }
    let (ax, ay) = (x & !f.sign, y & !f.sign);
    if ax == f.inf && ay == f.inf && ((x ^ y) & f.sign) != 0 {
        return f.invalid(flags);
    }
    if ax == f.inf {
        return x;
    }
    if ay == f.inf {
        return y;
    }
    f.pack(f.unpack(x).add(f.unpack(y), f.mode), flags)
}

pub(super) fn fp_sub(f: Format, x: u64, y: u64, flags: &mut u32) -> u64 {
    if let Some(n) = f.propagate(&[x, y], flags) {
        return n;
    }
    fp_add(f, x, y ^ f.sign, flags)
}

pub(super) fn fp_mul(f: Format, x: u64, y: u64, extended: bool, flags: &mut u32) -> u64 {
    if let Some(n) = f.propagate(&[x, y], flags) {
        return n;
    }
    let (ax, ay) = (x & !f.sign, y & !f.sign);
    let s = (x ^ y) & f.sign;
    if ax == f.inf || ay == f.inf {
        if ax == 0 || ay == 0 {
            return if extended {
                s | f.pack(
                    Finite {
                        neg: false,
                        mag: 2,
                        exp: 0,
                    },
                    &mut 0,
                )
            } else {
                f.invalid(flags)
            };
        }
        return s | f.inf;
    }
    f.pack(f.unpack(x).mul(f.unpack(y)), flags)
}

pub(super) fn fp_fma(f: Format, x: u64, y: u64, z: u64, flags: &mut u32) -> u64 {
    let (ax, ay) = (x & !f.sign, y & !f.sign);
    if (ax == 0 && ay == f.inf || ay == 0 && ax == f.inf) && !f.signaling(z) {
        return f.invalid(flags);
    }
    if let Some(n) = f.propagate(&[z, x, y], flags) {
        return n;
    }
    if ax == f.inf || ay == f.inf {
        let s = (x ^ y) & f.sign;
        if z & !f.sign == f.inf && z & f.sign != s {
            return f.invalid(flags);
        }
        return s | f.inf;
    }
    if z & !f.sign == f.inf {
        return z;
    }
    let prod = f.unpack(x).mul(f.unpack(y));
    f.pack(prod.add(f.unpack(z), f.mode), flags)
}

fn fp_extremum(f: Format, x: u64, y: u64, min: bool, number: bool, flags: &mut u32) -> u64 {
    if number && !f.signaling(x) && !f.signaling(y) && f.nan(x) != f.nan(y) {
        return if f.nan(x) { y } else { x };
    }
    if let Some(n) = f.propagate(&[x, y], flags) {
        return n;
    }
    if ((x | y) & !f.sign) == 0 {
        return if min { x | y } else { x & y };
    }
    if (fp_compare(f, x, y, false, flags) == 8) == min {
        x
    } else {
        y
    }
}

fn fp_recip_step(f: Format, x: u64, y: u64, sqrt: bool, flags: &mut u32) -> u64 {
    let nx = x ^ f.sign;
    if let Some(n) = f.propagate(&[nx, y], flags) {
        return n;
    }
    let (ax, ay) = (nx & !f.sign, y & !f.sign);
    if (ax == 0 && ay == f.inf) || (ay == 0 && ax == f.inf) {
        let val = Finite {
            neg: false,
            mag: if sqrt { 3 } else { 2 },
            exp: if sqrt { -1 } else { 0 },
        };
        return f.pack(val, flags);
    }
    if ax == f.inf || ay == f.inf {
        return ((nx ^ y) & f.sign) | f.inf;
    }
    let c = Finite {
        neg: false,
        mag: if sqrt { 3 } else { 2 },
        exp: 0,
    };
    let mut sum = f.unpack(nx).mul(f.unpack(y)).add(c, f.mode);
    if sqrt {
        sum.exp -= 1;
    }
    f.pack(sum, flags)
}

fn fp_narrow_odd(src_f: Format, dst_f: Format, x: u64, flags: &mut u32) -> u64 {
    if let Some(n) = src_f.propagate(&[x], flags) {
        let payload = (u128::from(n & (src_f.sign - 1)) << dst_f.frac) >> src_f.frac;
        return (if n & src_f.sign != 0 { dst_f.sign } else { 0 })
            | dst_f.inf
            | (payload as u64 & ((1 << dst_f.frac) - 1));
    }
    if x & (src_f.sign - 1) == src_f.inf {
        return dst_f.inf | if x & src_f.sign != 0 { dst_f.sign } else { 0 };
    }
    let mut trunc = dst_f;
    trunc.mode = 3;
    let mut inexact = 0;
    let res = trunc.pack(src_f.unpack(x), &mut inexact);
    *flags |= inexact;
    if inexact & IXC != 0 && (res & !dst_f.sign) != dst_f.inf {
        res | 1
    } else {
        res
    }
}

pub(super) fn pack_lanes(n: u8, bits: u8, mut f: impl FnMut(u8) -> u64) -> u128 {
    let mut out = 0u128;
    for i in 0..n {
        out |= u128::from(f(i)) << (bits * i);
    }
    out
}

pub(super) fn exec_fp_ext(
    (d, a, b): (u128, u128, u128),
    fpcr: u32,
    fpsr: &mut u32,
    op: FpExtOp,
    bits: u8,
    q: bool,
) -> u128 {
    use FpExtOp::*;
    let f = Format::new(bits, fpcr);
    let mask = ones(bits);
    let lane = |reg: u128, i: u8| (reg >> (bits * i)) as u64 & mask;
    let count = if q { 128 / bits } else { 64 / bits };
    let mut flags = 0u32;

    let res = match op {
        Elem {
            kind,
            index,
            scalar,
        } => {
            let elem = f.flush(lane(b, index), &mut flags);
            pack_lanes(if scalar { 1 } else { count }, bits, |i| {
                let x = f.flush(lane(a, i), &mut flags);
                match kind {
                    FpElemKind::Mul => fp_mul(f, x, elem, false, &mut flags),
                    FpElemKind::MulX => fp_mul(f, x, elem, true, &mut flags),
                    FpElemKind::Mla => {
                        fp_fma(f, x, elem, f.flush(lane(d, i), &mut flags), &mut flags)
                    }
                    FpElemKind::Mls => fp_fma(
                        f,
                        x ^ f.sign,
                        elem,
                        f.flush(lane(d, i), &mut flags),
                        &mut flags,
                    ),
                }
            })
        }
        Addp { scalar } if scalar => u128::from(fp_add(
            f,
            f.flush(lane(a, 0), &mut flags),
            f.flush(lane(a, 1), &mut flags),
            &mut flags,
        )),
        Addp { .. } => {
            let src = |i: u8| {
                if i < count {
                    lane(a, i)
                } else {
                    lane(b, i - count)
                }
            };
            pack_lanes(count, bits, |i| {
                fp_add(
                    f,
                    f.flush(src(2 * i), &mut flags),
                    f.flush(src(2 * i + 1), &mut flags),
                    &mut flags,
                )
            })
        }
        Abd { scalar } => pack_lanes(if scalar { 1 } else { count }, bits, |i| {
            let x = f.flush(lane(a, i), &mut flags);
            let y = f.flush(lane(b, i), &mut flags);
            fp_sub(f, x, y, &mut flags) & !f.sign
        }),
        MulX { scalar } => pack_lanes(if scalar { 1 } else { count }, bits, |i| {
            fp_mul(
                f,
                f.flush(lane(a, i), &mut flags),
                f.flush(lane(b, i), &mut flags),
                true,
                &mut flags,
            )
        }),
        Extremum {
            min,
            number,
            across: true,
            ..
        } => {
            let reduce4 = |base: u8, flags: &mut u32| {
                let e = [0, 1, 2, 3].map(|i| f.flush(lane(a, base + i), flags));
                let p0 = fp_extremum(f, e[0], e[1], min, number, flags);
                let p1 = fp_extremum(f, e[2], e[3], min, number, flags);
                fp_extremum(f, p0, p1, min, number, flags)
            };
            let lo = reduce4(0, &mut flags);
            let res = if count == 8 {
                let hi = reduce4(4, &mut flags);
                fp_extremum(f, lo, hi, min, number, &mut flags)
            } else {
                lo
            };
            u128::from(res)
        }
        Extremum {
            min,
            number,
            scalar: true,
            ..
        } => u128::from(fp_extremum(
            f,
            f.flush(lane(a, 0), &mut flags),
            f.flush(lane(a, 1), &mut flags),
            min,
            number,
            &mut flags,
        )),
        Extremum {
            min,
            number,
            pairwise,
            ..
        } => {
            let src = |i: u8| {
                if i < count {
                    lane(a, i)
                } else {
                    lane(b, i - count)
                }
            };
            pack_lanes(count, bits, |i| {
                let (x, y) = if pairwise {
                    (src(2 * i), src(2 * i + 1))
                } else {
                    (lane(a, i), lane(b, i))
                };
                fp_extremum(
                    f,
                    f.flush(x, &mut flags),
                    f.flush(y, &mut flags),
                    min,
                    number,
                    &mut flags,
                )
            })
        }
        Compare {
            cond,
            abs,
            zero,
            scalar,
        } => {
            let signal = !matches!(cond, FpCmpCond::Eq);
            pack_lanes(if scalar { 1 } else { count }, bits, |i| {
                let mut x = f.flush(lane(a, i), &mut flags);
                let mut y = if zero {
                    0
                } else {
                    f.flush(lane(b, i), &mut flags)
                };
                if abs {
                    x &= !f.sign;
                    y &= !f.sign;
                }
                let cmp = fp_compare(f, x, y, signal, &mut flags);
                let yes = match cond {
                    FpCmpCond::Eq => cmp == 6,
                    FpCmpCond::Ge => cmp == 6 || cmp == 2,
                    FpCmpCond::Gt => cmp == 2,
                    FpCmpCond::Le => cmp == 6 || cmp == 8,
                    FpCmpCond::Lt => cmp == 8,
                };
                if yes { mask } else { 0 }
            })
        }
        Round { mode } => pack_lanes(count, bits, |i| {
            let x = f.flush(lane(a, i), &mut flags);
            if let Some(n) = f.propagate(&[x], &mut flags) {
                n
            } else if (x & !f.sign) == 0 || (x & !f.sign) == f.inf {
                x
            } else {
                let r = f.unpack(x).integral(
                    if mode >= 6 { f.mode } else { mode },
                    mode == 6,
                    &mut flags,
                );
                f.pack(r, &mut flags)
            }
        }),
        CvtInt {
            unsigned,
            mode,
            scalar,
        } => pack_lanes(if scalar { 1 } else { count }, bits, |i| {
            let x = f.flush(lane(a, i), &mut flags);
            super::fp16::fp_to_int(f, x, bits, unsigned, mode, &mut flags)
        }),
        CvtFixed {
            to_int,
            unsigned,
            fbits,
            scalar,
        } => pack_lanes(if scalar { 1 } else { count }, bits, |i| {
            if to_int {
                let x = f.flush(lane(a, i), &mut flags);
                super::fp16::fp_to_fixed(f, x, bits, unsigned, fbits, &mut flags)
            } else {
                let raw = lane(a, i);
                let iv = if unsigned {
                    i128::from(raw)
                } else {
                    i128::from(sign(raw, bits) as i64)
                };
                let fin = Finite {
                    neg: iv < 0,
                    mag: iv.unsigned_abs(),
                    exp: -i32::from(fbits),
                };
                f.pack(fin, &mut flags)
            }
        }),
        Widen => {
            let dst_f = Format::new(64, fpcr);
            let offset = if q { 2 } else { 0 };
            pack_lanes(2, 64, |i| {
                f.convert(dst_f, f.flush(lane(a, i + offset), &mut flags), &mut flags)
            })
        }
        Narrow { odd, scalar } => {
            let dst_f = Format::new(32, fpcr);
            let cvt = |x, fl: &mut u32| {
                if odd {
                    fp_narrow_odd(f, dst_f, x, fl)
                } else {
                    f.convert(dst_f, x, fl)
                }
            };
            if scalar {
                u128::from(cvt(f.flush(lane(a, 0), &mut flags), &mut flags))
            } else {
                let half =
                    pack_lanes(2, 32, |i| cvt(f.flush(lane(a, i), &mut flags), &mut flags)) as u64;
                if q {
                    (u128::from(half) << 64) | u128::from(d as u64)
                } else {
                    u128::from(half)
                }
            }
        }
        RecipEst { sqrt, scalar } => pack_lanes(if scalar { 1 } else { count }, bits, |i| {
            let raw = lane(a, i);
            if sqrt {
                fp_rsqrt_est(f, raw, &mut flags)
            } else {
                fp_recip_est(f, raw, &mut flags)
            }
        }),
        RecipStep { sqrt, scalar } => pack_lanes(if scalar { 1 } else { count }, bits, |i| {
            fp_recip_step(
                f,
                f.flush(lane(a, i), &mut flags),
                f.flush(lane(b, i), &mut flags),
                sqrt,
                &mut flags,
            )
        }),
        RecipExp => {
            let x = f.flush(lane(a, 0), &mut flags);
            let val = if let Some(n) = f.propagate(&[x], &mut flags) {
                n
            } else {
                let s = x & f.sign;
                let exp_bits = (x & f.inf) >> f.frac;
                let max_exp = f.inf >> f.frac;
                if exp_bits == max_exp {
                    s
                } else if exp_bits == 0 {
                    s | ((max_exp - 1) << f.frac)
                } else {
                    s | ((max_exp - exp_bits) << f.frac)
                }
            };
            u128::from(val)
        }
        Fp16(op16) => super::fp16::exec_fp16_op((d, a, b), f, q, op16, &mut flags),
    };
    *fpsr |= flags;
    res
}
