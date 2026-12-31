use super::{DecodeFault, Instruction};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FloatOp {
    Add,
    Sub,
    Mul,
    NegMul,
    Div,
    Sqrt,
    Abs,
    Neg,
    Move,
    Immediate(u8),
    FromGpr,
    ToGpr,
    Fused {
        ra: u8,
        neg_add: bool,
        neg_product: bool,
    },
    Compare {
        signal: bool,
        zero: bool,
    },
    Select(u8),
    Extremum {
        min: bool,
        number: bool,
    },
    Convert,
    ToInt {
        unsigned: bool,
        mode: u8,
    },
    FromInt {
        unsigned: bool,
    },
    Integral(u8),
    Mask {
        cond: u8,
        zero: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FloatInsn {
    pub op: FloatOp,
    pub rd: u8,
    pub rn: u8,
    pub rm: u8,
    pub bits: u8,
    pub lanes: u8,
    pub int_bits: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CryptoOp {
    Sha(ShaOp),
    Aes { inverse: bool, mix: bool },
    Pmull { upper: bool, wide: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShaOp {
    Sha1C,
    Sha1P,
    Sha1M,
    Sha1Su0,
    Sha1H,
    Sha1Su1,
    Sha256H,
    Sha256H2,
    Sha256Su0,
    Sha256Su1,
}

fn decode_sha(w: u32) -> Result<Instruction, DecodeFault> {
    use ShaOp::*;
    let code = (w >> 12) & 7;
    let op = match (w & (1 << 21) != 0, code) {
        (false, 0) => Sha1C,
        (false, 1) => Sha1P,
        (false, 2) => Sha1M,
        (false, 3) => Sha1Su0,
        (false, 4) => Sha256H,
        (false, 5) => Sha256H2,
        (false, 6) => Sha256Su1,
        (true, 0) => Sha1H,
        (true, 1) => Sha1Su1,
        (true, 2) => Sha256Su0,
        _ => return Err(DecodeFault::Undefined),
    };
    Ok(Instruction::Crypto {
        op: CryptoOp::Sha(op),
        rd: w as u8 & 31,
        rn: (w >> 5) as u8 & 31,
        rm: (w >> 16) as u8 & 31,
    })
}

fn scalar_fp_bits(w: u32) -> Option<u8> {
    match (w >> 22) & 3 {
        0 => Some(32),
        1 => Some(64),
        3 => Some(16),
        _ => None,
    }
}

fn scalar(w: u32) -> Result<Option<(FloatOp, u8)>, DecodeFault> {
    use FloatOp::*;
    let sf = w >> 31 != 0;
    if w & 0x7f20_fc00 == 0x1e20_0000 {
        // Leave FMOV .D[1], FJCVTZS, and FMOV W/X <-> H to scalar_fp_ext.
        if matches!(w & 0xffff_fc00, 0x9eae_0000 | 0x9eaf_0000 | 0x1e7e_0000)
            || w & 0x7ffe_fc00 == 0x1ee6_0000
        {
            return Ok(None);
        }
        let bits = scalar_fp_bits(w).ok_or(DecodeFault::Undefined)?;
        let code = (w >> 16) as u8 & 31;
        let unsigned = code & 1 != 0;
        let op = match code {
            0 | 1 | 8 | 9 | 16 | 17 | 24 | 25 => ToInt {
                unsigned,
                mode: code >> 3,
            },
            4 | 5 => ToInt { unsigned, mode: 4 },
            2 | 3 => FromInt { unsigned },
            6 if (bits == 32 && !sf) || (bits == 64 && sf) => ToGpr,
            7 if (bits == 32 && !sf) || (bits == 64 && sf) => FromGpr,
            _ => return Err(DecodeFault::Undefined),
        };
        return Ok(Some((op, bits)));
    }
    let op = match w {
        _ if w & 0xff00_0000 == 0x1f00_0000 => {
            let neg_add = w & (1 << 21) != 0;
            Fused {
                ra: (w >> 10) as u8 & 31,
                neg_add,
                neg_product: neg_add ^ (w & (1 << 15) != 0),
            }
        }
        _ if w & 0xff20_1c00 == 0x1e20_1000 => {
            if w & 0x03e0 != 0 {
                return Err(DecodeFault::Undefined);
            }
            Immediate((w >> 13) as u8)
        }
        _ if w & 0xff20_fc00 == 0x1e20_2000 => {
            if w & 7 != 0 || (w & 8 != 0 && (w >> 16) & 31 != 0) {
                return Err(DecodeFault::Undefined);
            }
            Compare {
                signal: w & 16 != 0,
                zero: w & 8 != 0,
            }
        }
        _ if w & 0xff20_0c00 == 0x1e20_0c00 => Select((w >> 12) as u8 & 15),
        _ if w & 0xff20_0c00 == 0x1e20_0800 => match w >> 12 & 15 {
            0 => Mul,
            1 => Div,
            2 => Add,
            3 => Sub,
            4..=7 => Extremum {
                min: w & (1 << 12) != 0,
                number: w & (1 << 13) != 0,
            },
            8 => NegMul,
            _ => return Err(DecodeFault::Undefined),
        },
        _ if w & 0xff20_7c00 == 0x1e20_4000 => {
            let bits = scalar_fp_bits(w).ok_or(DecodeFault::Undefined)?;
            let op = match w >> 15 & 63 {
                0 => Move,
                1 => Abs,
                2 => Neg,
                3 => Sqrt,
                4 if bits == 64 => Convert,
                5 if bits == 32 => Convert,
                4 | 5 if bits == 16 => return Ok(None),
                7 | 16..=19 if bits != 16 => return Ok(None),
                6 if bits == 64 => return Ok(None), // BFCVT H, S
                n @ (8..=12 | 14 | 15) => Integral(n as u8 & 7),
                _ => return Err(DecodeFault::Undefined),
            };
            return Ok(Some((op, bits)));
        }
        _ if w & 0x7f20_0000 == 0x1e20_0000 || w & 0x7f00_0000 == 0x1f00_0000 => {
            return Err(DecodeFault::Undefined);
        }
        _ => return Ok(None),
    };
    let bits = scalar_fp_bits(w).ok_or(DecodeFault::Undefined)?;
    Ok(Some((op, bits)))
}

fn vector(w: u32) -> Option<FloatOp> {
    use FloatOp::*;
    let unsigned = w >> 29 & 1 != 0;
    let high = w >> 23 & 1 != 0;
    Some(match w & 0xbfa0_fc00 {
        0x0e20_d400 => Add,
        0x0ea0_d400 => Sub,
        0x2e20_dc00 => Mul,
        0x2e20_fc00 => Div,
        0x0e20_cc00 | 0x0ea0_cc00 => Fused {
            ra: w as u8 & 31,
            neg_product: high,
            neg_add: false,
        },
        0x0e20_f400 | 0x0ea0_f400 => Extremum {
            min: high,
            number: false,
        },
        0x0e20_e400 => Mask {
            cond: 0,
            zero: false,
        },
        0x2ea0_e400 => Mask {
            cond: 12,
            zero: false,
        },
        0x2e20_e400 => Mask {
            cond: 10,
            zero: false,
        },
        _ => match w & 0xbfbf_fc00 {
            0x0ea0_f800 => Abs,
            0x2ea0_f800 => Neg,
            0x2ea1_f800 => Sqrt,
            0x0e21_d800 | 0x2e21_d800 => FromInt { unsigned },
            0x0ea1_b800 | 0x2ea1_b800 => ToInt { unsigned, mode: 3 },
            0x0ea0_d800 => Mask {
                cond: 0,
                zero: true,
            },
            0x0ea0_c800 => Mask {
                cond: 12,
                zero: true,
            },
            0x2ea0_c800 => Mask {
                cond: 10,
                zero: true,
            },
            _ => return None,
        },
    })
}

pub(super) fn decode(w: u32) -> Result<Instruction, DecodeFault> {
    let rd = w as u8 & 31;
    let rn = (w >> 5) as u8 & 31;
    let rm = (w >> 16) as u8 & 31;
    let q = w & (1 << 30) != 0;
    if w & 0xff20_0c00 == 0x1e20_0400 {
        let bits = scalar_fp_bits(w).ok_or(DecodeFault::Undefined)?;
        let cmp = FloatInsn {
            op: FloatOp::Compare {
                signal: w & 16 != 0,
                zero: false,
            },
            rd,
            rn,
            rm,
            bits,
            lanes: 1,
            int_bits: bits,
        };
        return Ok(crate::IsaExt::FloatCondCompare {
            cmp,
            cond: (w >> 12) as u8 & 15,
            nzcv: rd & 15,
        }
        .into());
    }
    if w & 0xffe0_8c00 == 0x5e00_0000 || w & 0xffff_cc00 == 0x5e28_0800 {
        return decode_sha(w);
    }
    let (op, bits, lanes, int_bits) = if let Some((op, bits)) = scalar(w)? {
        (op, bits, 1, 32 << (w >> 31))
    } else if let Some(op) = vector(w) {
        let bits = 32 << ((w >> 22) & 1);
        if bits == 64 && !q {
            return Err(DecodeFault::Undefined);
        }
        (op, bits, (if q { 128 } else { 64 }) / bits, bits)
    } else {
        let op = match w {
            _ if w & 0xffff_cc00 == 0x4e28_4800 => CryptoOp::Aes {
                inverse: w & 0x1000 != 0,
                mix: w & 0x2000 != 0,
            },
            _ if matches!(w & 0xbfe0_fc00, 0x0ee0_e000 | 0x0e20_e000) => CryptoOp::Pmull {
                upper: q,
                wide: w & (1 << 23) != 0,
            },
            _ => return crate::neon::decode_ext(w),
        };
        return Ok(Instruction::Crypto { op, rd, rn, rm });
    };
    Ok(Instruction::Float(FloatInsn {
        op,
        rd,
        rn,
        rm,
        bits,
        lanes,
        int_bits,
    }))
}
