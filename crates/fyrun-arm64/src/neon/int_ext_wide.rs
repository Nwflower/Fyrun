//! Execution for saturating, high-half narrowing, rounding shift, and scalar AdvSIMD integer ops.
use super::exec::FPSR_QC;
use super::int_ext_wide_decode::IntExt2Op;
use crate::decode::{ones, sign};

fn pack(count: u8, bits: u8, mut lane: impl FnMut(u8) -> u64) -> u128 {
    let mut out = 0u128;
    let mask = ones(bits);
    for i in 0..count {
        out |= u128::from(lane(i) & mask) << (i * bits);
    }
    out
}

fn sat_s_i128(val: i128, bits: u8, qc: &mut bool) -> i128 {
    let min = -(1i128 << (u32::from(bits) - 1));
    let max = (1i128 << (u32::from(bits) - 1)) - 1;
    let c = val.clamp(min, max);
    if c != val {
        *qc = true;
    }
    c
}

fn sat_s(val: i128, bits: u8, qc: &mut bool) -> u64 {
    sat_s_i128(val, bits, qc) as u64
}

fn sat_u(val: i128, bits: u8, qc: &mut bool) -> u64 {
    let max = if bits == 64 {
        i128::from(u64::MAX)
    } else {
        (1i128 << u32::from(bits)) - 1
    };
    let c = val.clamp(0, max);
    if c != val {
        *qc = true;
    }
    c as u64
}

fn shift_reg_lane(
    val: u64,
    shift: i8,
    bits: u8,
    signed: bool,
    round: bool,
    sat: bool,
    qc: &mut bool,
) -> u64 {
    let x = if signed {
        i128::from(sign(val, bits) as i64)
    } else {
        i128::from(val)
    };
    if shift >= 0 {
        let n = shift as u32;
        if sat {
            if n >= 127 {
                return if x == 0 {
                    0
                } else if signed {
                    sat_s(if x > 0 { i128::MAX } else { i128::MIN }, bits, qc)
                } else {
                    sat_u(i128::MAX, bits, qc)
                };
            }
            let shifted = x
                .checked_shl(n)
                .unwrap_or(if x < 0 { i128::MIN } else { i128::MAX });
            if x != 0 && (shifted >> n) != x {
                return if signed {
                    sat_s(if x > 0 { i128::MAX } else { i128::MIN }, bits, qc)
                } else {
                    sat_u(i128::MAX, bits, qc)
                };
            }
            if signed {
                sat_s(shifted, bits, qc)
            } else {
                sat_u(shifted, bits, qc)
            }
        } else if n >= u32::from(bits) {
            0
        } else {
            val << n
        }
    } else {
        let n = u32::from(shift.unsigned_abs());
        if n > u32::from(bits) {
            if signed && x < 0 {
                if round { 0 } else { u64::MAX }
            } else {
                0
            }
        } else {
            let bias = if round { 1i128 << (n - 1) } else { 0 };
            ((x + bias) >> n) as u64
        }
    }
}

pub(super) fn exec_int_ext2(
    d: u128,
    a: u128,
    b: u128,
    fpsr: &mut u32,
    op: IntExt2Op,
    bits: u8,
    q: bool,
) -> u128 {
    use IntExt2Op::*;
    let total = if q { 128 } else { 64 };
    let count = total / bits;
    let lane = |reg: u128, i: u8| (reg >> (bits * i)) as u64 & ones(bits);
    let wide = |reg: u128, i: u8| (reg >> (2 * bits * i)) as u64 & ones(2 * bits);
    let sext_l = |v: u64| i128::from(sign(v, bits) as i64);
    let offset = u8::from(q) * (64 / bits);
    let mut qc = false;

    let res = match op {
        AddSubHn { sub, round } => {
            let bias = if round {
                1u128 << (u32::from(bits) - 1)
            } else {
                0
            };
            let half = pack(64 / bits, bits, |i| {
                let x = u128::from(wide(a, i));
                let y = u128::from(wide(b, i));
                let v = if sub {
                    x.wrapping_sub(y).wrapping_add(bias)
                } else {
                    x.wrapping_add(y).wrapping_add(bias)
                };
                (v >> bits) as u64
            });
            if q {
                (half << 64) | u128::from(d as u64)
            } else {
                half
            }
        }
        Sqdmulh {
            round,
            scalar,
            index,
        } => {
            let n = if scalar { 1 } else { count };
            let bias = if round {
                1i128 << (u32::from(bits) - 1)
            } else {
                0
            };
            pack(n, bits, |i| {
                let rhs = lane(b, index.unwrap_or(i));
                let v = (2 * sext_l(lane(a, i)) * sext_l(rhs) + bias) >> bits;
                sat_s(v, bits, &mut qc)
            })
        }
        Sqrdmla { sub, scalar, index } => {
            let n = if scalar { 1 } else { count };
            let bias = 1i128 << (u32::from(bits) - 1);
            pack(n, bits, |i| {
                let rhs = lane(b, index.unwrap_or(i));
                let prod = 2 * sext_l(lane(a, i)) * sext_l(rhs);
                let acc = sext_l(lane(d, i)) << bits;
                let v = (if sub { acc - prod } else { acc + prod } + bias) >> bits;
                sat_s(v, bits, &mut qc)
            })
        }
        Sqdmull {
            mode,
            scalar,
            index,
        } => {
            let n = if scalar { 1 } else { 64 / bits };
            let off = if scalar { 0 } else { offset };
            pack(n, 2 * bits, |i| {
                let rhs = lane(b, index.unwrap_or(i + off));
                // Per ARM SQDMULL/SQDMLAL/SQDMLSL: saturate doubled product to 2*esize first
                // (updating sticky QC), then accumulate and saturate again.
                let prod = sat_s_i128(
                    2 * sext_l(lane(a, i + off)) * sext_l(rhs),
                    2 * bits,
                    &mut qc,
                );
                let v = match mode {
                    0 => return prod as u64,
                    1 => i128::from(sign(wide(d, i), 2 * bits) as i64) + prod,
                    _ => i128::from(sign(wide(d, i), 2 * bits) as i64) - prod,
                };
                sat_s(v, 2 * bits, &mut qc)
            })
        }
        Sra {
            signed,
            round,
            shift,
            scalar,
        } => {
            let n = if scalar { 1 } else { count };
            let bias = if round {
                1i128 << (u32::from(shift) - 1)
            } else {
                0
            };
            pack(n, bits, |i| {
                let x = if signed {
                    sext_l(lane(a, i))
                } else {
                    i128::from(lane(a, i))
                };
                let s = ((x + bias) >> shift) as u64;
                lane(d, i).wrapping_add(s)
            })
        }
        RegShift {
            signed,
            round,
            sat,
            scalar,
        } => {
            let n = if scalar { 1 } else { count };
            pack(n, bits, |i| {
                shift_reg_lane(
                    lane(a, i),
                    lane(b, i) as i8,
                    bits,
                    signed,
                    round,
                    sat,
                    &mut qc,
                )
            })
        }
        ImmSatShift {
            signed_in,
            signed_out,
            shift,
            scalar,
        } => {
            let n = if scalar { 1 } else { count };
            pack(n, bits, |i| {
                let x = if signed_in {
                    sext_l(lane(a, i))
                } else {
                    i128::from(lane(a, i))
                };
                let v = x << shift;
                if signed_out {
                    sat_s(v, bits, &mut qc)
                } else {
                    sat_u(v, bits, &mut qc)
                }
            })
        }
        SatShiftNarrow {
            signed_in,
            signed_out,
            round,
            shift,
            scalar,
        } => {
            let n = if scalar { 1 } else { 64 / bits };
            let bias = if round {
                1i128 << (u32::from(shift) - 1)
            } else {
                0
            };
            let half = pack(n, bits, |i| {
                let x = if signed_in {
                    i128::from(sign(wide(a, i), 2 * bits) as i64)
                } else {
                    i128::from(wide(a, i))
                };
                let v = (x + bias) >> shift;
                if signed_out {
                    sat_s(v, bits, &mut qc)
                } else {
                    sat_u(v, bits, &mut qc)
                }
            });
            if !scalar && q {
                (half << 64) | u128::from(d as u64)
            } else {
                half
            }
        }
        Abdl { signed, acc } => pack(64 / bits, 2 * bits, |i| {
            let diff = if signed {
                (sign(lane(a, i + offset), bits) as i64)
                    .abs_diff(sign(lane(b, i + offset), bits) as i64)
            } else {
                lane(a, i + offset).abs_diff(lane(b, i + offset))
            };
            if acc {
                wide(d, i).wrapping_add(diff)
            } else {
                diff
            }
        }),
        SatUnary { kind, scalar } => {
            let n = if scalar { 1 } else { count };
            pack(n, bits, |i| match kind {
                0 => sat_s(sext_l(lane(a, i)).abs(), bits, &mut qc),
                1 => sat_s(-sext_l(lane(a, i)), bits, &mut qc),
                2 => sat_s(sext_l(lane(d, i)) + i128::from(lane(a, i)), bits, &mut qc),
                _ => sat_u(i128::from(lane(d, i)) + sext_l(lane(a, i)), bits, &mut qc),
            })
        }
        ScalarArith { kind } => {
            let x = lane(a, 0);
            let y = lane(b, 0);
            let val = match kind {
                0 => x.wrapping_sub(y),
                1 => x.wrapping_neg(),
                2 => sat_s(sext_l(x) + sext_l(y), bits, &mut qc),
                3 => sat_u(i128::from(x) + i128::from(y), bits, &mut qc),
                4 => sat_s(sext_l(x) - sext_l(y), bits, &mut qc),
                _ => sat_u(i128::from(x) - i128::from(y), bits, &mut qc),
            };
            u128::from(val & ones(bits))
        }
        ScalarShiftImm { kind, shift } => {
            let x = a as u64;
            let old = d as u64;
            let val = match kind {
                0 => ((x as i64) >> shift.min(63)) as u64,
                1 => {
                    if shift >= 64 {
                        0
                    } else {
                        x >> shift
                    }
                }
                2 => ((i128::from(x as i64) + (1i128 << (shift - 1))) >> shift) as u64,
                3 => ((u128::from(x) + (1u128 << (shift - 1))) >> shift) as u64,
                4 => (x << shift) | (old & ((1u64 << shift) - 1)),
                _ => {
                    if shift == 64 {
                        old
                    } else {
                        (x >> shift) | (old & !(u64::MAX >> shift))
                    }
                }
            };
            u128::from(val)
        }
        ScalarCmp { kind, zero } => {
            let x = a as u64;
            let y = if zero { 0 } else { b as u64 };
            let yes = match kind {
                0 => x == y,
                1 => (x as i64) > (y as i64),
                2 => (x as i64) >= (y as i64),
                3 => x > y,
                4 => x >= y,
                5 => (x & y) != 0,
                6 => (x as i64) <= 0,
                _ => (x as i64) < 0,
            };
            if yes { u128::from(u64::MAX) } else { 0 }
        }
    };
    if qc {
        *fpsr |= FPSR_QC;
    }
    res
}
