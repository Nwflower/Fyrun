//! Decoder for extended AdvSIMD floating-point operations.
use crate::DecodeFault;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FpElemKind {
    Mul,
    MulX,
    Mla,
    Mls,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FpCmpCond {
    Eq,
    Ge,
    Gt,
    Le,
    Lt,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FpExtOp {
    Elem {
        kind: FpElemKind,
        index: u8,
        scalar: bool,
    },
    Addp {
        scalar: bool,
    },
    Abd {
        scalar: bool,
    },
    MulX {
        scalar: bool,
    },
    Extremum {
        min: bool,
        number: bool,
        pairwise: bool,
        across: bool,
        scalar: bool,
    },
    Compare {
        cond: FpCmpCond,
        abs: bool,
        zero: bool,
        scalar: bool,
    },
    Round {
        mode: u8,
    },
    CvtInt {
        unsigned: bool,
        mode: u8,
        scalar: bool,
    },
    CvtFixed {
        to_int: bool,
        unsigned: bool,
        fbits: u8,
        scalar: bool,
    },
    Widen,
    Narrow {
        odd: bool,
        scalar: bool,
    },
    RecipEst {
        sqrt: bool,
        scalar: bool,
    },
    RecipStep {
        sqrt: bool,
        scalar: bool,
    },
    RecipExp,
    Fp16(super::fp16::Fp16Op),
}

fn check_q(scalar: bool, q: bool, bits: u8) -> Result<(), DecodeFault> {
    if (scalar && !q) || (!scalar && bits == 64 && !q) {
        Err(DecodeFault::Undefined)
    } else {
        Ok(())
    }
}

fn decode_three_same(
    w: u32,
    scalar: bool,
    u: bool,
    q: bool,
    bits: u8,
) -> Result<Option<FpExtOp>, DecodeFault> {
    use FpExtOp::*;
    let high = w & (1 << 23) != 0;
    let opc = (w >> 11) & 0x1f;
    let op = match (scalar, u, high, opc) {
        (false, true, false, 0b11010) => Addp { scalar: false },
        (_, true, true, 0b11010) => Abd { scalar },
        (_, false, false, 0b11011) => MulX { scalar },
        (false, false, _, 0b11000) => Extremum {
            min: high,
            number: true,
            pairwise: false,
            across: false,
            scalar: false,
        },
        (false, true, _, 0b11110) => Extremum {
            min: high,
            number: false,
            pairwise: true,
            across: false,
            scalar: false,
        },
        (false, true, _, 0b11000) => Extremum {
            min: high,
            number: true,
            pairwise: true,
            across: false,
            scalar: false,
        },
        (_, true, _, 0b11101) => Compare {
            cond: if high { FpCmpCond::Gt } else { FpCmpCond::Ge },
            abs: true,
            zero: false,
            scalar,
        },
        (true, false, false, 0b11100) => Compare {
            cond: FpCmpCond::Eq,
            abs: false,
            zero: false,
            scalar: true,
        },
        (true, true, _, 0b11100) => Compare {
            cond: if high { FpCmpCond::Gt } else { FpCmpCond::Ge },
            abs: false,
            zero: false,
            scalar: true,
        },
        (_, false, _, 0b11111) => RecipStep { sqrt: high, scalar },
        _ => return Ok(None),
    };
    check_q(scalar, q, bits)?;
    Ok(Some(op))
}

fn decode_two_reg_misc(
    w: u32,
    scalar: bool,
    u: bool,
    q: bool,
    bits: u8,
) -> Result<Option<(FpExtOp, u8)>, DecodeFault> {
    use FpCmpCond::*;
    use FpExtOp::*;
    let high = w & (1 << 23) != 0;
    let opc = (w >> 12) & 0x1f;
    let cmp = |cond| Compare {
        cond,
        abs: false,
        zero: true,
        scalar,
    };
    let cvt = |mode| CvtInt {
        unsigned: u,
        mode,
        scalar,
    };
    let (op, width) = match (scalar, u, high, opc) {
        (false, false, true, 0b01110) => (cmp(Lt), bits),
        (false, true, true, 0b01101) => (cmp(Le), bits),
        (true, false, true, 0b01101) => (cmp(Eq), bits),
        (true, true, true, 0b01100) => (cmp(Ge), bits),
        (true, false, true, 0b01100) => (cmp(Gt), bits),
        (true, true, true, 0b01101) => (cmp(Le), bits),
        (true, false, true, 0b01110) => (cmp(Lt), bits),
        (false, false, false, 0b11000) => (Round { mode: 0 }, bits),
        (false, false, true, 0b11000) => (Round { mode: 1 }, bits),
        (false, false, false, 0b11001) => (Round { mode: 2 }, bits),
        (false, false, true, 0b11001) => (Round { mode: 3 }, bits),
        (false, true, false, 0b11000) => (Round { mode: 4 }, bits),
        (false, true, false, 0b11001) => (Round { mode: 6 }, bits),
        (false, true, true, 0b11001) => (Round { mode: 7 }, bits),
        (_, _, false, 0b11010) => (cvt(0), bits),
        (_, _, true, 0b11010) => (cvt(1), bits),
        (_, _, false, 0b11011) => (cvt(2), bits),
        (true, true, true, 0b11011) => (cvt(3), bits),
        (_, _, false, 0b11100) => (cvt(4), bits),
        (_, _, true, 0b11101) => (RecipEst { sqrt: u, scalar }, bits),
        (true, false, true, 0b11111) => (RecipExp, bits),
        (false, false, false, 0b10111) if bits == 64 => (Widen, 32),
        (false, false, false, 0b10110) if bits == 64 => (
            Narrow {
                odd: false,
                scalar: false,
            },
            64,
        ),
        (_, true, false, 0b10110) if bits == 64 => (Narrow { odd: true, scalar }, 64),
        // Leave valid vector FCVTN/FCVTL (H<->S), vector BFCVTN, and FP16 scalar FMAXNM/FMINNM to later/other decoders.
        (false, false, false, 0b10110 | 0b10111) if bits == 32 => return Ok(None),
        (false, false, true, 0b10110) if bits == 32 => return Ok(None),
        (true, false, true, 0b10110 | 0b10111) if !q && bits == 64 => return Ok(None),
        (_, _, _, 0b10110 | 0b10111) => return Err(DecodeFault::Undefined),
        _ => return Ok(None),
    };
    if scalar && !q {
        return Err(DecodeFault::Undefined);
    }
    if !matches!(op, Widen | Narrow { .. }) {
        check_q(scalar, q, width)?;
    }
    Ok(Some((op, width)))
}

pub(super) fn decode_fp_ext(w: u32) -> Result<Option<(FpExtOp, u8, u8)>, DecodeFault> {
    use FpExtOp::*;
    let q = w & (1 << 30) != 0;
    let u = w & (1 << 29) != 0;
    let scalar = w & (1 << 28) != 0;
    let rm = (w >> 16) as u8 & 31;
    let bits = 32u8 << ((w >> 22) & 1);

    // Indexed-element FP: FMLA, FMLS, FMUL, FMULX (F16/F32/F64, vector & scalar).
    if w & 0x8f00_0400 == 0x0f00_0000 {
        let opcode = (w >> 12) & 0xf;
        let kind = match (u, opcode) {
            (false, 0b0001) => FpElemKind::Mla,
            (false, 0b0101) => FpElemKind::Mls,
            (false, 0b1001) => FpElemKind::Mul,
            (true, 0b1001) => FpElemKind::MulX,
            _ => return Ok(None),
        };
        let sz2 = (w >> 22) & 3;
        let l = ((w >> 21) & 1) as u8;
        let h = ((w >> 11) & 1) as u8;
        let (ebits, eff_rm, index) = match sz2 {
            0 => {
                if scalar && !q {
                    return Err(DecodeFault::Undefined);
                }
                let m = ((w >> 20) & 1) as u8;
                (16u8, rm & 15, (h << 2) | (l << 1) | m)
            }
            1 => return Err(DecodeFault::Undefined),
            2 => {
                check_q(scalar, q, 32)?;
                (32u8, rm, (h << 1) | l)
            }
            _ => {
                check_q(scalar, q, 64)?;
                if l != 0 {
                    return Err(DecodeFault::Undefined);
                }
                (64u8, rm, h)
            }
        };
        return Ok(Some((
            Elem {
                kind,
                index,
                scalar,
            },
            ebits,
            eff_rm,
        )));
    }

    // Shift-by-immediate fixed-point SCVTF/UCVTF/FCVTZS/FCVTZU (F16/F32/F64, vector & scalar).
    if w & 0x8f80_0400 == 0x0f00_0400 {
        let imm7 = ((w >> 16) & 0x7f) as u8;
        let opcode = (w >> 11) & 0x1f;
        if imm7 >= 8 && matches!(opcode, 0b11100 | 0b11111) {
            if imm7 < 16 {
                return Err(DecodeFault::Undefined);
            }
            let width = 1u8 << imm7.ilog2();
            check_q(scalar, q, width)?;
            let fbits = (width << 1) - imm7;
            return Ok(Some((
                CvtFixed {
                    to_int: opcode == 0b11111,
                    unsigned: u,
                    fbits,
                    scalar,
                },
                width,
                rm,
            )));
        }
    }

    if w & 0x8f20_0400 == 0x0e20_0400
        && let Some(op) = decode_three_same(w, scalar, u, q, bits)?
    {
        return Ok(Some((op, bits, rm)));
    }

    if w & 0x8f3f_0c00 == 0x0e30_0800 {
        let high = w & (1 << 23) != 0;
        let matched = match w & 0xffbf_fc00 {
            0x7e30_d800 => Some((Addp { scalar: true }, bits)),
            0x7e30_f800 | 0x7eb0_f800 => Some((
                Extremum {
                    min: high,
                    number: false,
                    pairwise: true,
                    across: false,
                    scalar: true,
                },
                bits,
            )),
            0x7e30_c800 | 0x7eb0_c800 => Some((
                Extremum {
                    min: high,
                    number: true,
                    pairwise: true,
                    across: false,
                    scalar: true,
                },
                bits,
            )),
            0x6e30_f800 | 0x6eb0_f800 => Some((
                Extremum {
                    min: high,
                    number: false,
                    pairwise: false,
                    across: true,
                    scalar: false,
                },
                32,
            )),
            0x6e30_c800 | 0x6eb0_c800 => Some((
                Extremum {
                    min: high,
                    number: true,
                    pairwise: false,
                    across: true,
                    scalar: false,
                },
                32,
            )),
            _ => None,
        };
        if let Some((op, width)) = matched {
            if matches!(op, Extremum { across: true, .. }) && bits != 32 {
                return Err(DecodeFault::Undefined);
            }
            return Ok(Some((op, width, rm)));
        }
    }

    // ARMv8.2 FEAT_FP16 AdvSIMD vector & scalar extensions.
    if let Some(decoded) = super::fp16::decode_fp16_ext(w)? {
        return Ok(Some(decoded));
    }

    if w & 0x8f3e_0c00 == 0x0e20_0800
        && let Some((op, width)) = decode_two_reg_misc(w, scalar, u, q, bits)?
    {
        return Ok(Some((op, width, rm)));
    }

    Ok(None)
}
