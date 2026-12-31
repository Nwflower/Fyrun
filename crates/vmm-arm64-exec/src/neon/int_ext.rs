//! Extended AdvSIMD integer operations (indexed-element multiply/MLA/MLS/MULL, ABS, CLZ/CLS/RBIT, etc.).
use crate::DecodeFault;
use crate::decode::{ones, sign};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum IntElemKind {
    Mul,
    Mla,
    Mls,
    Mull { signed: bool },
    Mlal { signed: bool },
    Mlsl { signed: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum IntExtOp {
    ElemMul {
        kind: IntElemKind,
        index: u8,
    },
    Abs {
        scalar: bool,
    },
    Rbit,
    Clz,
    Cls,
    Abd {
        signed: bool,
        acc: bool,
    },
    Addlp {
        signed: bool,
    },
    SubLong {
        signed: bool,
        wide: bool,
    },
    Mlsl {
        signed: bool,
    },
    Hadd {
        signed: bool,
        round: bool,
        sub: bool,
    },
    Sqxtn {
        unsigned: bool,
    },
    Pmul,
    Tbx {
        len: u8,
    },
}

pub(super) fn decode_int_ext(w: u32) -> Result<Option<(IntExtOp, u8, u8)>, DecodeFault> {
    use IntExtOp::*;
    let q = w & (1 << 30) != 0;
    let u = w & (1 << 29) != 0;
    let size = ((w >> 22) & 3) as u8;
    let bits = 8u8 << size;
    let rm = (w >> 16) as u8 & 31;

    // AdvSIMD vector indexed-element integer multiply family (bit 28=0, bit 10=0).
    if w & 0x9f00_0400 == 0x0f00_0000 {
        let opcode = (w >> 12) & 0xf;
        let kind = match (u, opcode) {
            (false, 0b1000) => Some(IntElemKind::Mul),
            (true, 0b0000) => Some(IntElemKind::Mla),
            (true, 0b0100) => Some(IntElemKind::Mls),
            (_, 0b1010) => Some(IntElemKind::Mull { signed: !u }),
            (_, 0b0010) => Some(IntElemKind::Mlal { signed: !u }),
            (_, 0b0110) => Some(IntElemKind::Mlsl { signed: !u }),
            _ => None,
        };
        if let Some(kind) = kind {
            if !matches!(size, 1 | 2) {
                return Err(DecodeFault::Undefined);
            }
            let h = ((w >> 11) & 1) as u8;
            let l = ((w >> 21) & 1) as u8;
            let (eff_rm, index) = if size == 1 {
                (rm & 15, (h << 2) | (l << 1) | (rm >> 4))
            } else {
                (rm, (h << 1) | l)
            };
            return Ok(Some((ElemMul { kind, index }, bits, eff_rm)));
        }
    }

    // TBX (table vector lookup extension).
    if w & 0xbfe0_9c00 == 0x0e00_1000 {
        return Ok(Some((
            Tbx {
                len: ((w >> 13) & 3) as u8 + 1,
            },
            8,
            rm,
        )));
    }

    // Scalar ABS d, d
    if w & 0xffff_fc00 == 0x5ee0_b800 {
        return Ok(Some((Abs { scalar: true }, 64, rm)));
    }

    // Two-register miscellaneous integer extensions.
    match w & 0xbf3f_fc00 {
        0x0e20_b800 => {
            if bits == 64 && !q {
                return Err(DecodeFault::Undefined);
            }
            return Ok(Some((Abs { scalar: false }, bits, rm)));
        }
        0x2e20_5800 if size == 1 => return Ok(Some((Rbit, 8, rm))),
        0x2e20_4800 if size < 3 => return Ok(Some((Clz, bits, rm))),
        0x0e20_4800 if size < 3 => return Ok(Some((Cls, bits, rm))),
        0x0e20_2800 | 0x2e20_2800 if size < 3 => {
            return Ok(Some((Addlp { signed: !u }, bits, rm)));
        }
        0x0e21_4800 if size < 3 => return Ok(Some((Sqxtn { unsigned: false }, bits, rm))),
        0x2e21_2800 if size < 3 => return Ok(Some((Sqxtn { unsigned: true }, bits, rm))),
        _ => {}
    }

    // Three-same & three-different integer extensions.
    match w & 0xbf20_fc00 {
        0x0e20_7400 | 0x2e20_7400 if size < 3 => {
            return Ok(Some((
                Abd {
                    signed: !u,
                    acc: false,
                },
                bits,
                rm,
            )));
        }
        0x0e20_7c00 | 0x2e20_7c00 if size < 3 => {
            return Ok(Some((
                Abd {
                    signed: !u,
                    acc: true,
                },
                bits,
                rm,
            )));
        }
        0x0e20_0400 | 0x2e20_0400 if size < 3 => {
            return Ok(Some((
                Hadd {
                    signed: !u,
                    round: false,
                    sub: false,
                },
                bits,
                rm,
            )));
        }
        0x0e20_1400 | 0x2e20_1400 if size < 3 => {
            return Ok(Some((
                Hadd {
                    signed: !u,
                    round: true,
                    sub: false,
                },
                bits,
                rm,
            )));
        }
        0x0e20_2400 | 0x2e20_2400 if size < 3 => {
            return Ok(Some((
                Hadd {
                    signed: !u,
                    round: false,
                    sub: true,
                },
                bits,
                rm,
            )));
        }
        0x2e20_9c00 if size == 0 => return Ok(Some((Pmul, 8, rm))),
        0x0e20_2000 | 0x2e20_2000 if size < 3 => {
            return Ok(Some((
                SubLong {
                    signed: !u,
                    wide: false,
                },
                bits,
                rm,
            )));
        }
        0x0e20_3000 | 0x2e20_3000 if size < 3 => {
            return Ok(Some((
                SubLong {
                    signed: !u,
                    wide: true,
                },
                bits,
                rm,
            )));
        }
        0x0e20_a000 | 0x2e20_a000 if size < 3 => return Ok(Some((Mlsl { signed: !u }, bits, rm))),
        _ => {}
    }

    Ok(None)
}

fn pack(count: u8, bits: u8, mut lane: impl FnMut(u8) -> u64) -> u128 {
    let mut out = 0u128;
    let mask = ones(bits);
    for i in 0..count {
        out |= u128::from(lane(i) & mask) << (i * bits);
    }
    out
}

pub(super) fn exec_int_ext(
    v: &[u128; 32],
    fpsr: &mut u32,
    op: IntExtOp,
    bits: u8,
    q: bool,
    (rd, rn, rm): (u8, u8, u8),
) -> u128 {
    use IntExtOp::*;
    let d = v[rd as usize];
    let a = v[rn as usize];
    let b = v[rm as usize];
    let total = if q { 128 } else { 64 };
    let count = total / bits;
    let lane = |reg: u128, i: u8| (reg >> (bits * i)) as u64 & ones(bits);
    let wide = |reg: u128, i: u8| (reg >> (2 * bits * i)) as u64 & ones(2 * bits);
    let extend = |x, signed| if signed { sign(x, bits) } else { x };
    let offset = u8::from(q) * (64 / bits);

    match op {
        ElemMul { kind, index } => {
            let elem = lane(b, index);
            match kind {
                IntElemKind::Mul => pack(count, bits, |i| lane(a, i).wrapping_mul(elem)),
                IntElemKind::Mla => pack(count, bits, |i| {
                    lane(d, i).wrapping_add(lane(a, i).wrapping_mul(elem))
                }),
                IntElemKind::Mls => pack(count, bits, |i| {
                    lane(d, i).wrapping_sub(lane(a, i).wrapping_mul(elem))
                }),
                IntElemKind::Mull { signed } => pack(64 / bits, bits * 2, |i| {
                    extend(lane(a, i + offset), signed).wrapping_mul(extend(elem, signed))
                }),
                IntElemKind::Mlal { signed } => pack(64 / bits, bits * 2, |i| {
                    wide(d, i).wrapping_add(
                        extend(lane(a, i + offset), signed).wrapping_mul(extend(elem, signed)),
                    )
                }),
                IntElemKind::Mlsl { signed } => pack(64 / bits, bits * 2, |i| {
                    wide(d, i).wrapping_sub(
                        extend(lane(a, i + offset), signed).wrapping_mul(extend(elem, signed)),
                    )
                }),
            }
        }
        Abs { scalar } => {
            let n = if scalar { 1 } else { count };
            pack(n, bits, |i| (sign(lane(a, i), bits) as i64).unsigned_abs())
        }
        Rbit => pack(total / 8, 8, |i| {
            u64::from((lane(a, i) as u8).reverse_bits())
        }),
        Clz => pack(count, bits, |i| {
            let shifted = lane(a, i) << (64 - bits);
            u64::from(shifted.leading_zeros().min(u32::from(bits)))
        }),
        Cls => pack(count, bits, |i| {
            let s = sign(lane(a, i), bits);
            let shifted = if (s >> 63) != 0 { !s } else { s } << (64 - bits);
            u64::from(
                shifted
                    .leading_zeros()
                    .min(u32::from(bits))
                    .saturating_sub(1),
            )
        }),
        Abd { signed, acc } => pack(count, bits, |i| {
            let diff = if signed {
                (sign(lane(a, i), bits) as i64).abs_diff(sign(lane(b, i), bits) as i64)
            } else {
                lane(a, i).abs_diff(lane(b, i))
            };
            if acc {
                lane(d, i).wrapping_add(diff)
            } else {
                diff
            }
        }),
        Addlp { signed } => pack(count / 2, 2 * bits, |i| {
            extend(lane(a, 2 * i), signed).wrapping_add(extend(lane(a, 2 * i + 1), signed))
        }),
        SubLong {
            signed,
            wide: wide_rn,
        } => pack(64 / bits, 2 * bits, |i| {
            let lhs = if wide_rn {
                wide(a, i)
            } else {
                extend(lane(a, i + offset), signed)
            };
            lhs.wrapping_sub(extend(lane(b, i + offset), signed))
        }),
        Mlsl { signed } => pack(64 / bits, 2 * bits, |i| {
            let prod = extend(lane(a, i + offset), signed)
                .wrapping_mul(extend(lane(b, i + offset), signed));
            wide(d, i).wrapping_sub(prod)
        }),
        Hadd { signed, round, sub } => pack(count, bits, |i| {
            if signed {
                let x = i128::from(sign(lane(a, i), bits) as i64);
                let y = i128::from(sign(lane(b, i), bits) as i64);
                let s = if sub {
                    x - y
                } else {
                    x + y + i128::from(round)
                };
                (s >> 1) as u64
            } else {
                let x = i128::from(lane(a, i));
                let y = i128::from(lane(b, i));
                let s = if sub {
                    x - y
                } else {
                    x + y + i128::from(round)
                };
                (s >> 1) as u64
            }
        }),
        Sqxtn { unsigned } => {
            let half = pack(64 / bits, bits, |i| {
                let x = sign(wide(a, i), 2 * bits) as i64;
                if unsigned {
                    let max = ones(bits) as i64;
                    if x < 0 {
                        *fpsr |= super::exec::FPSR_QC;
                        0
                    } else if x > max {
                        *fpsr |= super::exec::FPSR_QC;
                        max as u64
                    } else {
                        x as u64
                    }
                } else {
                    let min = -(1i64 << (bits - 1));
                    let max = (1i64 << (bits - 1)) - 1;
                    let c = x.clamp(min, max);
                    if c != x {
                        *fpsr |= super::exec::FPSR_QC;
                    }
                    c as u64
                }
            });
            if q {
                (half << 64) | u128::from(d as u64)
            } else {
                half
            }
        }
        Pmul => pack(total / 8, 8, |i| {
            let x = lane(a, i) as u8;
            let y = lane(b, i) as u8;
            let mut acc = 0u8;
            for bit in 0..8 {
                if (y >> bit) & 1 != 0 {
                    acc ^= x << bit;
                }
            }
            u64::from(acc)
        }),
        Tbx { len } => {
            let mut table = [0u8; 64];
            for k in 0..usize::from(len) {
                let reg = (usize::from(rn) + k) & 31;
                table[k * 16..(k + 1) * 16].copy_from_slice(&v[reg].to_le_bytes());
            }
            let idx = b.to_le_bytes();
            let limit = usize::from(len) * 16;
            let n = if q { 16 } else { 8 };
            let mut out = if q { d.to_le_bytes() } else { [0u8; 16] };
            if !q {
                out[..8].copy_from_slice(&(d as u64).to_le_bytes());
            }
            for i in 0..n {
                let pos = usize::from(idx[i]);
                if pos < limit {
                    out[i] = table[pos];
                }
            }
            u128::from_le_bytes(out)
        }
    }
}
