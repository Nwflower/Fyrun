//! A64 AdvSIMD / NEON 128-bit instruction decoder.
use crate::{DecodeFault, Instruction};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VectorOp {
    Dup { bits: u8, q: bool },
    DupElem { bits: u8, lane: u8, q: bool },
    Add { bits: u8, q: bool },
    Sub { bits: u8, q: bool },
    Mul { bits: u8, q: bool },
    Eor { q: bool },
    Orr { q: bool },
    And { q: bool },
    Bic { q: bool },
    Movi(u128),
    Shl { bits: u8, shift: u8, q: bool },
    Ushr { bits: u8, shift: u8, q: bool },
    Sshr { bits: u8, shift: u8, q: bool },
    Urshr { bits: u8, shift: u8, q: bool },
    Srshr { bits: u8, shift: u8, q: bool },
    Sri { bits: u8, shift: u8, q: bool },
    Sli { bits: u8, shift: u8, q: bool },
    // Width-changing shifts use the narrow lane size. Q selects its register half.
    Sshll { bits: u8, shift: u8, q: bool },
    Ushll { bits: u8, shift: u8, q: bool },
    Shll { bits: u8, q: bool },
    Shrn { bits: u8, shift: u8, q: bool },
    Rshrn { bits: u8, shift: u8, q: bool },
    Cmeq { bits: u8, q: bool },
    Cmgt { bits: u8, q: bool },
    Cmge { bits: u8, q: bool },
    Cmhi { bits: u8, q: bool },
    Cmhs { bits: u8, q: bool },
    Smin { bits: u8, q: bool },
    Smax { bits: u8, q: bool },
    Umin { bits: u8, q: bool },
    Umax { bits: u8, q: bool },
    Sqadd { bits: u8, q: bool },
    Uqadd { bits: u8, q: bool },
    Sqsub { bits: u8, q: bool },
    Uqsub { bits: u8, q: bool },
    Umov { bits: u8, lane: u8 },
    Smov { bits: u8, lane: u8, q: bool },
    Ins { bits: u8, lane: u8 },
    Ext { imm: u8, q: bool },
    Tbl { len: u8, q: bool },
}

pub(super) fn imm5_elem(imm5: u8) -> Option<(u8, u8)> {
    if imm5 == 0 {
        return None;
    }
    let tz = imm5.trailing_zeros() as u8;
    if tz > 3 {
        return None;
    }
    Some((8u8 << tz, imm5 >> (tz + 1)))
}

pub(super) fn replicate(val: u64, bits: u8, q: bool) -> u128 {
    let mask = if bits == 64 {
        u64::MAX
    } else {
        (1u64 << bits) - 1
    };
    let mut lane = val & mask;
    let mut w = bits;
    while w < 64 {
        lane |= lane << w;
        w *= 2;
    }
    if q {
        u128::from(lane) | (u128::from(lane) << 64)
    } else {
        u128::from(lane)
    }
}

fn decode_movi(w: u32) -> Result<Option<VectorOp>, DecodeFault> {
    if w & 0x9ff8_0400 != 0x0f00_0400 {
        return Ok(None);
    }
    let q = (w >> 30) & 1 != 0;
    let op = (w >> 29) & 1 != 0;
    let cmode = ((w >> 12) & 15) as u8;
    if w & (1 << 11) != 0 {
        // With o2=1 only FEAT_FP16 FMOV .4H/.8H is allocated.
        return Err(if !op && cmode == 15 {
            DecodeFault::Unimplemented
        } else {
            DecodeFault::Undefined
        });
    }
    let imm8 = ((((w >> 16) & 7) << 5) | ((w >> 5) & 31)) as u64;
    // Arm AdvSIMDExpandImm, cmode=1111. VFPExpandImm constructs
    // a:NOT(b):Replicate(b,E-3):cd:efgh:Zeros(F-4).
    if cmode == 15 {
        if op && !q {
            return Err(DecodeFault::Undefined);
        }
        let (bits, frac, exp_bits) = if op { (64, 52, 11) } else { (32, 23, 8) };
        let sign = (imm8 >> 7) << (bits - 1);
        let top = 1u64 << (exp_bits - 1);
        let exponent = if imm8 & 64 == 0 { top } else { top - 4 };
        let lane = sign | (exponent << frac) | ((imm8 & 63) << (frac - 4));
        return Ok(Some(VectorOp::Movi(replicate(lane, bits, q))));
    }
    let val = if !op {
        match cmode {
            0 | 2 | 4 | 6 => replicate(imm8 << ((cmode >> 1) * 8), 32, q),
            8 | 10 => replicate(imm8 << (((cmode >> 1) & 1) * 8), 16, q),
            12 | 13 => {
                let shift = if cmode == 12 { 8 } else { 16 };
                replicate((imm8 << shift) | ((1u64 << shift) - 1), 32, q)
            }
            14 => replicate(imm8, 8, q),
            _ => return Ok(None),
        }
    } else {
        match cmode {
            0 | 2 | 4 | 6 => replicate(!(imm8 << ((cmode >> 1) * 8)), 32, q),
            8 | 10 => replicate(!(imm8 << (((cmode >> 1) & 1) * 8)), 16, q),
            12 | 13 => {
                let shift = if cmode == 12 { 8 } else { 16 };
                replicate(!((imm8 << shift) | ((1u64 << shift) - 1)), 32, q)
            }
            14 => {
                let mut lane = 0u64;
                for i in 0..8 {
                    if (imm8 >> i) & 1 != 0 {
                        lane |= 0xffu64 << (i * 8);
                    }
                }
                replicate(lane, 64, q)
            }
            _ => return Ok(None),
        }
    };
    Ok(Some(VectorOp::Movi(val)))
}

fn decode_shift(w: u32, q: bool) -> Result<Option<VectorOp>, DecodeFault> {
    let imm7 = ((w >> 16) & 0x7f) as u8;
    if imm7 < 8 {
        // immh == 0 belongs to modified immediates.
        return Ok(None);
    }
    let bits = 1u8 << imm7.ilog2();
    let opcode = (w >> 11) & 0x1f;
    let u = (w >> 29) & 1 != 0;
    if bits == 64 && (!q || matches!(opcode, 0b10000 | 0b10001 | 0b10100)) {
        return Err(DecodeFault::Undefined);
    }
    // bits <= imm7 < 2*bits, so left is 0..bits and right is 1..=bits.
    let left = imm7 - bits;
    let shift = match opcode {
        0b01010 | 0b10100 => left,
        _ => bits - left,
    };
    let op = match (u, opcode) {
        (false, 0b00000) => VectorOp::Sshr { bits, shift, q },
        (true, 0b00000) => VectorOp::Ushr { bits, shift, q },
        (false, 0b00100) => VectorOp::Srshr { bits, shift, q },
        (true, 0b00100) => VectorOp::Urshr { bits, shift, q },
        (true, 0b01000) => VectorOp::Sri { bits, shift, q },
        (false, 0b01010) => VectorOp::Shl { bits, shift, q },
        (true, 0b01010) => VectorOp::Sli { bits, shift, q },
        (false, 0b10000) => VectorOp::Shrn { bits, shift, q },
        (false, 0b10001) => VectorOp::Rshrn { bits, shift, q },
        (false, 0b10100) => VectorOp::Sshll { bits, shift, q },
        (true, 0b10100) => VectorOp::Ushll { bits, shift, q },
        _ => return Ok(None),
    };
    Ok(Some(op))
}

fn decode_copy(w: u32) -> Result<Option<VectorOp>, DecodeFault> {
    let q = (w >> 30) & 1 != 0;
    let imm5 = ((w >> 16) & 31) as u8;
    let Some((bits, lane)) = imm5_elem(imm5) else {
        return Ok(None);
    };
    match w & 0xbfe0_fc00 {
        0x0e00_0c00 => {
            if bits == 64 && !q {
                return Err(DecodeFault::Undefined);
            }
            Ok(Some(VectorOp::Dup { bits, q }))
        }
        0x0e00_0400 => {
            if bits == 64 && !q {
                return Err(DecodeFault::Undefined);
            }
            Ok(Some(VectorOp::DupElem { bits, lane, q }))
        }
        0x0e00_3c00 => {
            if (bits == 64) != q {
                return Err(DecodeFault::Undefined);
            }
            Ok(Some(VectorOp::Umov { bits, lane }))
        }
        0x0e00_2c00 => {
            if bits >= 64 || (q && bits >= 64) {
                return Err(DecodeFault::Undefined);
            }
            Ok(Some(VectorOp::Smov { bits, lane, q }))
        }
        0x0e00_1c00 if q => Ok(Some(VectorOp::Ins { bits, lane })),
        _ => Ok(None),
    }
}

fn decode_three_same(w: u32, bits: u8, q: bool) -> Result<Option<VectorOp>, DecodeFault> {
    let check_no_64 = || {
        if bits == 64 {
            Err(DecodeFault::Undefined)
        } else {
            Ok(())
        }
    };
    let check_64q = || {
        if bits == 64 && !q {
            Err(DecodeFault::Undefined)
        } else {
            Ok(())
        }
    };
    Ok(Some(match w & 0xbf20_fc00 {
        0x0e20_8400 => {
            check_64q()?;
            VectorOp::Add { bits, q }
        }
        0x2e20_8400 => {
            check_64q()?;
            VectorOp::Sub { bits, q }
        }
        0x0e20_9c00 => {
            check_no_64()?;
            VectorOp::Mul { bits, q }
        }
        0x2e20_8c00 => {
            check_64q()?;
            VectorOp::Cmeq { bits, q }
        }
        0x0e20_3400 => {
            check_64q()?;
            VectorOp::Cmgt { bits, q }
        }
        0x0e20_3c00 => {
            check_64q()?;
            VectorOp::Cmge { bits, q }
        }
        0x2e20_3400 => {
            check_64q()?;
            VectorOp::Cmhi { bits, q }
        }
        0x2e20_3c00 => {
            check_64q()?;
            VectorOp::Cmhs { bits, q }
        }
        0x0e20_6c00 => {
            check_no_64()?;
            VectorOp::Smin { bits, q }
        }
        0x0e20_6400 => {
            check_no_64()?;
            VectorOp::Smax { bits, q }
        }
        0x2e20_6c00 => {
            check_no_64()?;
            VectorOp::Umin { bits, q }
        }
        0x2e20_6400 => {
            check_no_64()?;
            VectorOp::Umax { bits, q }
        }
        0x0e20_0c00 => {
            check_64q()?;
            VectorOp::Sqadd { bits, q }
        }
        0x2e20_0c00 => {
            check_64q()?;
            VectorOp::Uqadd { bits, q }
        }
        0x0e20_2c00 => {
            check_64q()?;
            VectorOp::Sqsub { bits, q }
        }
        0x2e20_2c00 => {
            check_64q()?;
            VectorOp::Uqsub { bits, q }
        }
        _ => return Ok(None),
    }))
}

pub fn decode_vector(w: u32) -> Result<Instruction, DecodeFault> {
    let q = (w >> 30) & 1 != 0;
    let size = ((w >> 22) & 3) as u8;
    let bits = 8u8 << size;
    let op = if let Some(op) = decode_three_same(w, bits, q)? {
        op
    } else {
        match w & 0xbfe0_fc00 {
            0x0e20_1c00 => VectorOp::And { q },
            0x0e60_1c00 => VectorOp::Bic { q },
            0x0ea0_1c00 => VectorOp::Orr { q },
            0x2e20_1c00 => VectorOp::Eor { q },
            _ if w & 0xbf3f_fc00 == 0x2e21_3800 => {
                if size == 3 {
                    return Err(DecodeFault::Undefined);
                }
                VectorOp::Shll { bits, q }
            }
            _ if w & 0xbfe0_8400 == 0x2e00_0000 => {
                let imm = ((w >> 11) & 15) as u8;
                if !q && imm >= 8 {
                    return Err(DecodeFault::Undefined);
                }
                VectorOp::Ext { imm, q }
            }
            _ if w & 0xbfe0_9c00 == 0x0e00_0000 => VectorOp::Tbl {
                len: ((w >> 13) & 3) as u8 + 1,
                q,
            },
            _ => {
                if let Some(op) = decode_copy(w)? {
                    op
                } else if let Some(op) = decode_movi(w)? {
                    op
                } else if w & 0x9f80_0400 == 0x0f00_0400
                    && let Some(op) = decode_shift(w, q)?
                {
                    op
                } else if w >> 29 == 7 {
                    return Err(DecodeFault::Undefined);
                } else {
                    return Err(DecodeFault::Unimplemented);
                }
            }
        }
    };
    Ok(Instruction::Vector {
        op,
        rd: w as u8 & 31,
        rn: (w >> 5) as u8 & 31,
        rm: (w >> 16) as u8 & 31,
    })
}
