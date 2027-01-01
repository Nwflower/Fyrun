//! A64 decode. Register 31 is interpreted by the operand role at execution time.
mod fp;
mod int_ext;
pub use fp::{CryptoOp, FloatInsn, FloatOp, ShaOp};
pub use int_ext::{ExtOp, IntExt};
pub use memory::{MemExt, Pair, PairKind};
mod mem;
use mem as memory;
mod sys;
use sys as system;

pub use crate::atomic::{AtomicInsn, AtomicOp, ExclusiveInsn};
pub use crate::neon::{VectorExtOp, VectorOp};

mod tlbi_range;
pub use tlbi_range::TlbiRange;
mod types;
pub use types::*;

pub fn ones(len: u8) -> u64 {
    u64::MAX >> (64 - len)
}
pub fn sign(value: u64, len: u8) -> u64 {
    (((value << (64 - len)) as i64) >> (64 - len)) as u64
}
pub fn ror(value: u64, rot: u8, width: u8) -> u64 {
    if rot == 0 {
        return value & ones(width);
    }
    ((value >> rot) | (value << (width - rot))) & ones(width)
}

fn logical_mask(word: u32, width: u8) -> Result<u64, DecodeFault> {
    let s = (word >> 10) as u8 & 63;
    let n = (word >> 22) as u8 & 1;
    let len = (n << 6) | (!s & 63);
    if len < 2 || (width == 32 && n != 0) {
        return Err(DecodeFault::Undefined);
    }
    let mut size = 1u8 << (7 - len.leading_zeros());
    let count = (s & (size - 1)) + 1;
    if count == size {
        return Err(DecodeFault::Undefined);
    }
    let mut value = ror(ones(count), (word >> 16) as u8 & (size - 1), size);
    while size < width {
        value |= value << size;
        size *= 2;
    }
    Ok(value)
}

fn branch(w: u32) -> Result<Instruction, DecodeFault> {
    let rt = w as u8 & 31;
    let key_b = w & 0x400 != 0;
    if w & 0xffdf_f81f == 0xd61f_081f || w & 0xffdf_f800 == 0xd71f_0800 {
        return Ok(crate::IsaExt::PauthBranch {
            rn: (w >> 5) as u8 & 31,
            modifier: (w & (1 << 24) != 0).then_some(rt),
            link: w & (1 << 21) != 0,
            key_b,
        }
        .into());
    }
    if w & 0xfeff_f800 == 0xd65f_0800 {
        if w & 0x0100_03ff != 0x3ff {
            return Err(DecodeFault::Undefined);
        }
        return Ok(crate::IsaExt::PauthBranch {
            rn: 30,
            modifier: Some(31),
            link: false,
            key_b,
        }
        .into());
    }
    let positive = w & (1 << 24) != 0;
    let delta = |bits| sign(u64::from(w >> 5), bits) << 2;
    let (kind, offset) = match w {
        _ if w & 0x7c00_0000 == 0x1400_0000 => (
            Branch::Direct { link: w >> 31 != 0 },
            sign(w.into(), 26) << 2,
        ),
        _ if w & 0xff00_0010 == 0x5400_0000 => (Branch::Condition(rt & 15), delta(19)),
        _ if w & 0x7e00_0000 == 0x3400_0000 => (
            Branch::Test {
                rt,
                mask: ones(if w >> 31 == 0 { 32 } else { 64 }),
                nonzero: positive,
            },
            delta(19),
        ),
        _ if w & 0x7e00_0000 == 0x3600_0000 => {
            let bit = ((w >> 26) & 32) | ((w >> 19) & 31);
            (
                Branch::Test {
                    rt,
                    mask: 1 << bit,
                    nonzero: positive,
                },
                delta(14),
            )
        }
        _ if matches!(w & 0xffff_fc1f, 0xd61f_0000 | 0xd63f_0000 | 0xd65f_0000) => (
            Branch::Register {
                link: w & (1 << 21) != 0,
                rn: (w >> 5) as u8 & 31,
            },
            0,
        ),
        _ => return system::decode(w),
    };
    Ok(Instruction::Branch { kind, offset })
}

fn integer(w: u32) -> Result<Instruction, DecodeFault> {
    use IntegerOp::*;
    let mut width = if w >> 31 != 0 { 64 } else { 32 };
    let rd = w as u8 & 31;
    let rn = (w >> 5) as u8 & 31;
    let rm = (w >> 16) as u8 & 31;
    let opc = (w >> 29) as u8 & 3;
    let shift = (w >> 22) as u8 & 3;
    let amount = (w >> 10) as u8 & 63;
    let shifted = Operand::Shifted {
        reg: rm,
        shift,
        amount,
    };
    let op = match w & 0x1f80_0000 {
        0x1000_0000 | 0x1080_0000 => {
            width = 64;
            let imm = ((w >> 5 & 0x7ffff) << 2) | u32::from(opc);
            Address {
                page: w >> 31 != 0,
                offset: sign(imm.into(), 21),
            }
        }
        0x1280_0000 => {
            let pos = ((w >> 21) & 3) * 16;
            if pos >= u32::from(width) || opc == 1 {
                return Err(DecodeFault::Undefined);
            }
            let bits = u64::from((w >> 5) & 65535) << pos;
            Move {
                bits: if opc == 0 { !bits } else { bits },
                keep: if opc == 3 { !(65535u64 << pos) } else { 0 },
            }
        }
        0x1100_0000 | 0x0b00_0000 | 0x0b80_0000 => {
            let rhs = if w & (1 << 28) != 0 {
                Operand::Immediate(u64::from(w >> 10 & 4095) << (shift * 12))
            } else if w & (1 << 21) != 0 {
                if shift != 0 || amount & 7 > 4 {
                    return Err(DecodeFault::Undefined);
                }
                Operand::Extended {
                    reg: rm,
                    option: amount >> 3,
                    amount: amount & 7,
                }
            } else {
                if shift == 3 || amount >= width {
                    return Err(DecodeFault::Undefined);
                }
                shifted
            };
            Add {
                subtract: opc & 2 != 0,
                flags: opc & 1 != 0,
                rhs,
            }
        }
        0x1200_0000 => Logical {
            opc,
            invert: false,
            rhs: Operand::Immediate(logical_mask(w, width)?),
        },
        0x0a00_0000 | 0x0a80_0000 => {
            if amount >= width {
                return Err(DecodeFault::Undefined);
            }
            Logical {
                opc,
                invert: w & (1 << 21) != 0,
                rhs: shifted,
            }
        }
        0x1300_0000 => {
            let rotate = (w >> 16) as u8 & 63;
            if opc == 3 || shift != (w >> 31) as u8 || rotate >= width || amount >= width {
                return Err(DecodeFault::Undefined);
            }
            Bitfield {
                opc,
                rotate,
                end: amount,
            }
        }
        0x1b00_0000 if w & 0x60e0_0000 == 0 => Multiply {
            subtract: w & (1 << 15) != 0,
            rm,
            ra: amount & 31,
        },
        _ if w & 0x3fe0_0800 == 0x1a80_0000 => Select {
            rm,
            cond: (w >> 12) as u8 & 15,
            op: (((w >> 29) & 2) | ((w >> 10) & 1)) as u8,
        },
        _ => return int_ext::decode(w),
    };
    Ok(Instruction::Integer { op, rd, rn, width })
}

pub fn decode(w: u32) -> Result<Instruction, DecodeFault> {
    match (w >> 25) & 15 {
        0 | 1 | 3 => Err(DecodeFault::Undefined),
        2 => Err(DecodeFault::Unimplemented), // SVE
        // LDTR/STTR have LDUR/STUR's imm9 and extension rules, but must
        // take the slow path even when the JIT has a privileged TLB hit.
        _ if w & 0x3f20_0c00 == 0x3800_0800 => {
            let (mut t, narrow) = match memory::decode(w & !(1 << 11))? {
                Instruction::Memory(t) => (t, false),
                Instruction::MemExt(MemExt::Signed(t, narrow)) => (t, narrow),
                _ => return Err(DecodeFault::Undefined),
            };
            t.index = Index::Unprivileged;
            Ok(Instruction::MemExt(MemExt::Signed(t, narrow)))
        }
        // LDPSW has LDP W's addressing and writeback, with both loads
        // sign-extended to X registers. Exclude the non-temporal space.
        _ if w & 0xfe40_0000 == 0x6840_0000 && (w >> 23) & 3 != 0 => {
            let Instruction::Memory(mut pair) = memory::decode(w & !(1 << 30))? else {
                return Err(DecodeFault::Undefined);
            };
            pair.signed = true;
            Ok(Instruction::MemExt(MemExt::Signed(pair, false)))
        }
        _ if w & 0x3fbf_fc00 == 0x089f_fc00 => {
            let load = w & (1 << 22) != 0;
            Ok(Instruction::Exclusive(ExclusiveInsn {
                rt: w as u8 & 31,
                rn: (w >> 5) as u8 & 31,
                rs: 31,
                bytes: 1 << (w >> 30),
                load,
                acquire: load,
                release: !load,
            }))
        }
        // The model issues no prefetch requests. PRFM (literal, unsigned
        // offset, extended register) and PRFUM never perform a guest load.
        _ if w & 0xff00_0000 == 0xd800_0000
            || w & 0xffc0_0000 == 0xf980_0000
            || w & 0xffe0_4c00 == 0xf8a0_4800
            || w & 0xffe0_0c00 == 0xf880_0000 =>
        {
            Ok(Instruction::Nop)
        }
        4 | 6 | 12 | 14 => memory::decode(w),
        7 | 15 => fp::decode(w),
        10 | 11 => branch(w),
        _ if w & 0xffff_0000 == 0xdac1_0000 => system::decode(w),
        _ => integer(w),
    }
}
