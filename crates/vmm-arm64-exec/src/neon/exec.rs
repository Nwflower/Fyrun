//! Reference scalar execution for A64 AdvSIMD / NEON 128-bit instructions.
use super::VectorOp;
use crate::CpuState;
use crate::decode::ones;

fn map_lanes(a: u128, b: u128, bits: u8, q: bool, mut f: impl FnMut(u64, u64) -> u64) -> u128 {
    let total = if q { 128 } else { 64 };
    let mask = ones(bits);
    let mut out = 0u128;
    for shift in (0..total).step_by(usize::from(bits)) {
        let la = (a >> shift) as u64 & mask;
        let lb = (b >> shift) as u64 & mask;
        out |= u128::from(f(la, lb) & mask) << shift;
    }
    out
}

fn sext(v: u64, bits: u8) -> i64 {
    ((v << (64 - bits)) as i64) >> (64 - bits)
}

fn widen(src: u128, bits: u8, shift: u8, upper: bool, signed: bool) -> u128 {
    let half = if upper {
        (src >> 64) as u64
    } else {
        src as u64
    };
    let mut out = 0;
    for offset in (0..64).step_by(usize::from(bits)) {
        let lane = (half >> offset) & ones(bits);
        let value = if signed {
            sext(lane, bits) as u64
        } else {
            lane
        };
        out |= u128::from((value << shift) & ones(2 * bits)) << (2 * offset);
    }
    out
}

fn narrow(src: u128, dst: u128, bits: u8, shift: u8, upper: bool, round: bool) -> u128 {
    let bias = u128::from(round) << (shift - 1);
    let mut half = 0;
    for offset in (0..64).step_by(usize::from(bits)) {
        let lane = (src >> (2 * offset)) & u128::from(ones(2 * bits));
        let value = (lane + bias) >> shift;
        half |= (value & u128::from(ones(bits))) << offset;
    }
    if upper {
        (half << 64) | u128::from(dst as u64)
    } else {
        half
    }
}

fn sat_signed_bounds(bits: u8) -> (i128, i128) {
    let max = (1i128 << (u32::from(bits) - 1)) - 1;
    (-(1i128 << (u32::from(bits) - 1)), max)
}

fn sat_unsigned_max(bits: u8) -> u128 {
    if bits == 64 {
        u128::from(u64::MAX)
    } else {
        (1u128 << u32::from(bits)) - 1
    }
}

pub(super) const FPSR_QC: u32 = 1 << 27;

fn lane_mask(q: bool) -> u128 {
    if q { u128::MAX } else { u128::from(u64::MAX) }
}

fn bool_lane(cond: bool) -> u64 {
    if cond { u64::MAX } else { 0 }
}

pub(crate) fn exec_vector(
    v: &mut [u128; 32],
    x: &mut [u64; 31],
    fpsr: &mut u32,
    op: VectorOp,
    rd: u8,
    rn: u8,
    rm: u8,
) {
    use VectorOp::*;
    let a = v[rn as usize];
    let b = v[rm as usize];
    let gpr = |r: u8| if r < 31 { x[r as usize] } else { 0 };
    let set_gpr = |x: &mut [u64; 31], r: u8, val: u64| {
        if r < 31 {
            x[r as usize] = val;
        }
    };
    let result = match op {
        Movi(val) => val,
        And { q } => (a & b) & lane_mask(q),
        Orr { q } => (a | b) & lane_mask(q),
        Eor { q } => (a ^ b) & lane_mask(q),
        Bic { q } => (a & !b) & lane_mask(q),
        Umov { bits, lane } => {
            set_gpr(
                x,
                rd,
                (a >> (u32::from(bits) * u32::from(lane))) as u64 & ones(bits),
            );
            return;
        }
        Smov { bits, lane, q } => {
            let raw = (a >> (u32::from(bits) * u32::from(lane))) as u64 & ones(bits);
            let signed = sext(raw, bits) as u64;
            set_gpr(
                x,
                rd,
                if q {
                    signed
                } else {
                    signed & u64::from(u32::MAX)
                },
            );
            return;
        }
        Ins { bits, lane } => {
            let shift = u32::from(bits) * u32::from(lane);
            let mask = u128::from(ones(bits)) << shift;
            let src = u128::from(gpr(rn) & ones(bits)) << shift;
            (v[rd as usize] & !mask) | src
        }
        Dup { bits, q } => {
            let src = gpr(rn);
            map_lanes(0, 0, bits, q, |_, _| src)
        }
        DupElem { bits, lane, q } => {
            let elem = (a >> (u32::from(bits) * u32::from(lane))) as u64 & ones(bits);
            map_lanes(0, 0, bits, q, |_, _| elem)
        }
        Add { bits, q } => map_lanes(a, b, bits, q, u64::wrapping_add),
        Sub { bits, q } => map_lanes(a, b, bits, q, u64::wrapping_sub),
        Mul { bits, q } => map_lanes(a, b, bits, q, u64::wrapping_mul),
        Shl { bits, shift, q } => {
            map_lanes(
                a,
                0,
                bits,
                q,
                |val, _| {
                    if shift >= bits { 0 } else { val << shift }
                },
            )
        }
        Ushr { bits, shift, q } => {
            map_lanes(
                a,
                0,
                bits,
                q,
                |val, _| {
                    if shift >= bits { 0 } else { val >> shift }
                },
            )
        }
        Sshr { bits, shift, q } => map_lanes(a, 0, bits, q, |val, _| {
            (sext(val, bits) >> shift.min(bits - 1)) as u64
        }),
        Srshr { bits, shift, q } => map_lanes(a, 0, bits, q, |val, _| {
            ((i128::from(sext(val, bits)) + (1i128 << (shift - 1))) >> shift) as u64
        }),
        Urshr { bits, shift, q } => map_lanes(a, 0, bits, q, |val, _| {
            ((u128::from(val) + (1u128 << (shift - 1))) >> shift) as u64
        }),
        Sli { bits, shift, q } => map_lanes(a, v[rd as usize], bits, q, |val, old| {
            (val << shift) | (old & ((1u64 << shift) - 1))
        }),
        Sri { bits, shift, q } => map_lanes(a, v[rd as usize], bits, q, |val, old| {
            if shift == bits {
                old
            } else {
                (val >> shift) | (old & !(ones(bits) >> shift))
            }
        }),
        Sshll { bits, shift, q } => widen(a, bits, shift, q, true),
        Ushll { bits, shift, q } => widen(a, bits, shift, q, false),
        Shll { bits, q } => widen(a, bits, bits, q, false),
        Shrn { bits, shift, q } => narrow(a, v[rd as usize], bits, shift, q, false),
        Rshrn { bits, shift, q } => narrow(a, v[rd as usize], bits, shift, q, true),
        Cmeq { bits, q } => map_lanes(a, b, bits, q, |l, r| bool_lane(l == r)),
        Cmgt { bits, q } => map_lanes(a, b, bits, q, |l, r| {
            bool_lane(sext(l, bits) > sext(r, bits))
        }),
        Cmge { bits, q } => map_lanes(a, b, bits, q, |l, r| {
            bool_lane(sext(l, bits) >= sext(r, bits))
        }),
        Cmhi { bits, q } => map_lanes(a, b, bits, q, |l, r| bool_lane(l > r)),
        Cmhs { bits, q } => map_lanes(a, b, bits, q, |l, r| bool_lane(l >= r)),
        Smin { bits, q } => map_lanes(a, b, bits, q, |l, r| {
            sext(l, bits).min(sext(r, bits)) as u64
        }),
        Smax { bits, q } => map_lanes(a, b, bits, q, |l, r| {
            sext(l, bits).max(sext(r, bits)) as u64
        }),
        Umin { bits, q } => map_lanes(a, b, bits, q, u64::min),
        Umax { bits, q } => map_lanes(a, b, bits, q, u64::max),
        Sqadd { bits, q } => {
            let (lo, hi) = sat_signed_bounds(bits);
            let mut saturated = false;
            let out = map_lanes(a, b, bits, q, |l, r| {
                let sum = i128::from(sext(l, bits)) + i128::from(sext(r, bits));
                let clamped = sum.clamp(lo, hi);
                if clamped != sum {
                    saturated = true;
                }
                clamped as u64
            });
            if saturated {
                *fpsr |= FPSR_QC;
            }
            out
        }
        Uqadd { bits, q } => {
            let hi = sat_unsigned_max(bits);
            let mut saturated = false;
            let out = map_lanes(a, b, bits, q, |l, r| {
                let sum = u128::from(l) + u128::from(r);
                let clamped = sum.min(hi);
                if clamped != sum {
                    saturated = true;
                }
                clamped as u64
            });
            if saturated {
                *fpsr |= FPSR_QC;
            }
            out
        }
        Sqsub { bits, q } => {
            let (lo, hi) = sat_signed_bounds(bits);
            let mut saturated = false;
            let out = map_lanes(a, b, bits, q, |l, r| {
                let diff = i128::from(sext(l, bits)) - i128::from(sext(r, bits));
                let clamped = diff.clamp(lo, hi);
                if clamped != diff {
                    saturated = true;
                }
                clamped as u64
            });
            if saturated {
                *fpsr |= FPSR_QC;
            }
            out
        }
        Uqsub { bits, q } => {
            let mut saturated = false;
            let out = map_lanes(a, b, bits, q, |l, r| {
                if l < r {
                    saturated = true;
                    0
                } else {
                    l - r
                }
            });
            if saturated {
                *fpsr |= FPSR_QC;
            }
            out
        }
        Ext { imm, q } => {
            if q {
                let s = usize::from(imm & 15);
                let mut buf = [0u8; 32];
                buf[..16].copy_from_slice(&a.to_le_bytes());
                buf[16..].copy_from_slice(&b.to_le_bytes());
                let mut out = [0u8; 16];
                out.copy_from_slice(&buf[s..s + 16]);
                u128::from_le_bytes(out)
            } else {
                let s = usize::from(imm & 7);
                let mut buf = [0u8; 16];
                buf[..8].copy_from_slice(&(a as u64).to_le_bytes());
                buf[8..].copy_from_slice(&(b as u64).to_le_bytes());
                let mut out = [0u8; 8];
                out.copy_from_slice(&buf[s..s + 8]);
                u128::from(u64::from_le_bytes(out))
            }
        }
        Tbl { len, q } => {
            let mut table = [0u8; 64];
            for k in 0..usize::from(len) {
                let reg = (usize::from(rn) + k) & 31;
                table[k * 16..(k + 1) * 16].copy_from_slice(&v[reg].to_le_bytes());
            }
            let idx = b.to_le_bytes();
            let limit = usize::from(len) * 16;
            let count = if q { 16 } else { 8 };
            let mut out = [0u8; 16];
            for i in 0..count {
                let pos = usize::from(idx[i]);
                if pos < limit {
                    out[i] = table[pos];
                }
            }
            u128::from_le_bytes(out)
        }
    };
    v[rd as usize] = result;
}

impl CpuState {
    pub(crate) fn vector(&mut self, op: VectorOp, rd: u8, rn: u8, rm: u8) {
        exec_vector(&mut self.v, &mut self.x, &mut self.fpsr, op, rd, rn, rm);
    }
}
