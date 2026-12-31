//! Extended AdvSIMD operations, including the A64 SHA-3 and SHA-512 encodings.
use super::crypto::Sha512Op;
use super::fp_ext_decode::{FpExtOp, decode_fp_ext};
use super::int_ext::{IntExtOp, decode_int_ext};
use super::int_ext_wide_decode::{IntExt2Op, decode_int_ext2};
use super::scalar_fp_ext::{ScalarFpExtOp, decode_scalar_fp_ext};
use crate::{DecodeFault, Instruction};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VectorExtOp {
    pub(super) kind: Kind,
    pub(super) bits: u8,
    pub(super) q: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Eor3 { ra: u8 },
    Bcax { ra: u8 },
    Xar { imm6: u8 },
    Rax1,
    Sha512(Sha512Op),
    Orn,
    Bsl,
    Bit,
    Bif,
    Not,
    Cnt,
    Uzp(bool),
    Trn(bool),
    Zip(bool),
    Rev(u8),
    Extrema { signed: bool, min: bool },
    Addv,
    Addp,
    ScalarAddp,
    Mla { sub: bool },
    Dot { signed: bool, index: Option<u8> },
    Mull { signed: bool },
    Xtn,
    Shift { signed: bool },
    CompareZero(ZeroCond),
    Cmtst,
    Neg,
    InsElem { dst: u8, src: u8 },
    ScalarDup(u8),
    LogicalImm { clear: bool, imm: u32 },
    Adalp { signed: bool },
    Addlv { signed: bool },
    AddLong { signed: bool, wide: bool },
    Mlal { signed: bool },
    Uqxtn,
    UmullElem(u8),
    PairExtrema { signed: bool, min: bool },
    ScalarAdd,
    ScalarShl(u8),
    ScalarCvtf { unsigned: bool },
    ScalarFcvtzs,
    Fp(FpExtOp),
    Int(IntExtOp),
    Int2(IntExt2Op),
    ScalarFp(ScalarFpExtOp),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ZeroCond {
    Eq,
    Ge,
    Gt,
    Le,
    Lt,
}

fn instruction_with_rm(w: u32, kind: Kind, bits: u8, rm: u8) -> Instruction {
    crate::IsaExt::VectorExt {
        op: VectorExtOp {
            kind,
            bits,
            q: w & (1 << 30) != 0,
        },
        rd: w as u8 & 31,
        rn: (w >> 5) as u8 & 31,
        rm,
    }
    .into()
}

fn instruction(w: u32, kind: Kind, bits: u8) -> Instruction {
    // In the halfword indexed form, M selects a lane, not a register.
    let rm = (w >> 16) as u8
        & if matches!(kind, Kind::UmullElem(_)) && bits == 16 {
            15
        } else {
            31
        };
    instruction_with_rm(w, kind, bits, rm)
}

fn decode_special(w: u32, bits: u8) -> Result<Instruction, DecodeFault> {
    use Kind::*;
    let imm5 = (w >> 16) as u8 & 31;
    let (kind, width) = match w {
        _ if w & 0xffe0_8400 == 0x6e00_0400 || w & 0xffe0_fc00 == 0x5e00_0400 => {
            let (width, dst) = super::decode::imm5_elem(imm5).ok_or(DecodeFault::Undefined)?;
            let kind = if w & (1 << 29) != 0 {
                // INS ignores imm4 bits below the element size.
                let src = ((w >> 11) as u8 & 15) >> imm5.trailing_zeros();
                InsElem { dst, src }
            } else {
                ScalarDup(dst)
            };
            (kind, width)
        }
        _ if w & 0x9ff8_0c00 == 0x0f00_0400 => {
            let cmode = (w >> 12) & 15;
            let width = match cmode {
                1 | 3 | 5 | 7 => 32,
                9 | 11 => 16,
                _ => return super::decode::decode_vector(w),
            };
            let imm8 = ((w >> 16) & 7) << 5 | ((w >> 5) & 31);
            let imm = imm8 << (8 * ((cmode >> 1) & 3));
            (
                LogicalImm {
                    clear: w & (1 << 29) != 0,
                    imm,
                },
                width,
            )
        }
        _ if w & 0xbf00_f400 == 0x2f00_a000 => {
            let hl = (((w >> 11) & 1) << 1 | (w >> 21) & 1) as u8;
            let index = match bits {
                16 => (hl << 1) | (imm5 >> 4),
                32 => hl,
                _ => return Err(DecodeFault::Undefined),
            };
            (UmullElem(index), bits)
        }
        _ if w & 0xffe0_fc00 == 0x5ee0_8400 => (ScalarAdd, 64),
        _ if w & 0xffc0_fc00 == 0x5f40_5400 => (ScalarShl((w >> 16) as u8 & 63), 64),
        // FloatInsn with one lane uses a GPR for its integer operand.
        // These conversions read and write the SIMD register file instead.
        _ => {
            let kind = match w & 0xffbf_fc00 {
                0x7e21_d800 => ScalarCvtf { unsigned: true },
                0x5e21_d800 => ScalarCvtf { unsigned: false },
                0x5ea1_b800 => ScalarFcvtzs,
                _ => {
                    if let Some((op, width, rm)) = decode_fp_ext(w)? {
                        return Ok(instruction_with_rm(w, Fp(op), width, rm));
                    }
                    if let Some((op, width, rm)) = decode_int_ext(w)? {
                        return Ok(instruction_with_rm(w, Int(op), width, rm));
                    }
                    if let Some((op, width, rm)) = decode_int_ext2(w)? {
                        return Ok(instruction_with_rm(w, Int2(op), width, rm));
                    }
                    if let Some((op, width)) = decode_scalar_fp_ext(w)? {
                        return Ok(instruction_with_rm(w, ScalarFp(op), width, 0));
                    }
                    return super::decode::decode_vector(w);
                }
            };
            (kind, 32 << ((w >> 22) & 1))
        }
    };
    Ok(instruction(w, kind, width))
}

fn decode_crypto(w: u32) -> Result<Instruction, DecodeFault> {
    use Kind::*;
    let ra = (w >> 10) as u8 & 31;
    let (kind, bits) = match w & 0xffe0_fc00 {
        0xce60_8000 => (Sha512(Sha512Op::H), 64),
        0xce60_8400 => (Sha512(Sha512Op::H2), 64),
        0xce60_8800 => (Sha512(Sha512Op::Su1), 64),
        0xce60_8c00 => (Rax1, 64),
        _ if w & 0xffff_fc00 == 0xcec0_8000 => (Sha512(Sha512Op::Su0), 64),
        _ if w & 0xffe0_8000 == 0xce00_0000 => (Eor3 { ra }, 8),
        _ if w & 0xffe0_8000 == 0xce20_0000 => (Bcax { ra }, 8),
        _ if w & 0xffe0_0000 == 0xce80_0000 => {
            let imm6 = (w >> 10) as u8 & 63;
            (Xar { imm6 }, 64)
        }
        _ => return Err(DecodeFault::Undefined),
    };
    Ok(instruction(w, kind, bits))
}

pub(crate) fn decode_ext(w: u32) -> Result<Instruction, DecodeFault> {
    use Kind::*;
    if w >> 24 == 0xce {
        return decode_crypto(w);
    }
    let bits = 8 << ((w >> 22) & 3);
    let q = w & (1 << 30) != 0;
    let second = w & (1 << 14) != 0;
    let u = w & (1 << 29) != 0;
    let kind = match w & 0xbfe0_fc00 {
        0x0e80_9400 | 0x2e80_9400 => Dot {
            signed: !u,
            index: None,
        },
        // H:L selects a four-byte group. M remains the high bit of Rm.
        _ if w & 0x9fc0_f400 == 0x0f80_e000 => Dot {
            signed: !u,
            index: Some((((w >> 10) & 2) | ((w >> 21) & 1)) as u8),
        },
        0x0ee0_1c00 => Orn,
        0x2e60_1c00 => Bsl,
        0x2ea0_1c00 => Bit,
        0x2ee0_1c00 => Bif,
        _ if w & 0xffff_fc00 == 0x5ef1_b800 => ScalarAddp,
        _ if w & 0xbfff_fc00 == 0x2e20_5800 => Not,
        _ if w & 0xbfff_fc00 == 0x0e20_5800 => Cnt,
        _ => match w & 0xbf20_fc00 {
            0x0e00_1800 | 0x0e00_5800 => Uzp(second),
            0x0e00_2800 | 0x0e00_6800 => Trn(second),
            0x0e00_3800 | 0x0e00_7800 => Zip(second),
            0x0e20_bc00 => Addp,
            0x0e20_9400 | 0x2e20_9400 => Mla { sub: u },
            0x0e20_c000 | 0x2e20_c000 => Mull { signed: !u },
            0x0e20_4400 | 0x2e20_4400 => Shift { signed: !u },
            0x0e20_8c00 => Cmtst,
            0x0e20_0000 | 0x2e20_0000 => AddLong {
                signed: !u,
                wide: false,
            },
            0x0e20_1000 | 0x2e20_1000 => AddLong {
                signed: !u,
                wide: true,
            },
            0x0e20_8000 | 0x2e20_8000 => Mlal { signed: !u },
            0x0e20_a400 | 0x2e20_a400 => PairExtrema {
                signed: !u,
                min: false,
            },
            0x0e20_ac00 | 0x2e20_ac00 => PairExtrema {
                signed: !u,
                min: true,
            },
            _ => match w & 0xbf3f_fc00 {
                0x0e20_1800 => Rev(16),
                0x2e20_0800 => Rev(32),
                0x0e20_0800 => Rev(64),
                0x0e30_a800 | 0x2e30_a800 | 0x0e31_a800 | 0x2e31_a800 => Extrema {
                    signed: !u,
                    min: w & (1 << 16) != 0,
                },
                0x0e31_b800 => Addv,
                0x0e21_2800 => Xtn,
                0x0e20_9800 => CompareZero(ZeroCond::Eq),
                0x2e20_8800 => CompareZero(ZeroCond::Ge),
                0x0e20_8800 => CompareZero(ZeroCond::Gt),
                0x2e20_9800 => CompareZero(ZeroCond::Le),
                0x0e20_a800 => CompareZero(ZeroCond::Lt),
                0x2e20_b800 => Neg,
                0x0e20_6800 | 0x2e20_6800 => Adalp { signed: !u },
                0x0e30_3800 | 0x2e30_3800 => Addlv { signed: !u },
                0x2e21_4800 => Uqxtn,
                _ => return decode_special(w, bits),
            },
        },
    };
    let valid = match kind {
        Uzp(_) | Trn(_) | Zip(_) | Addp | Shift { .. } | CompareZero(_) | Cmtst | Neg => {
            bits < 64 || q
        }
        Mla { .. }
        | Mull { .. }
        | Xtn
        | Adalp { .. }
        | AddLong { .. }
        | Mlal { .. }
        | Uqxtn
        | PairExtrema { .. } => bits < 64,
        Rev(block) => bits < block,
        Extrema { .. } | Addv | Addlv { .. } => bits < 32 || (bits == 32 && q),
        _ => true,
    };
    if !valid {
        return Err(DecodeFault::Undefined);
    }
    Ok(instruction(w, kind, bits))
}
