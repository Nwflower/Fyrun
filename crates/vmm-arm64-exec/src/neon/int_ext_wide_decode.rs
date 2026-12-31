//! Decoder for saturating, high-half narrowing, rounding shift, and scalar AdvSIMD integer ops.
use crate::DecodeFault;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum IntExt2Op {
    AddSubHn {
        sub: bool,
        round: bool,
    },
    Sqdmulh {
        round: bool,
        scalar: bool,
        index: Option<u8>,
    },
    Sqrdmla {
        sub: bool,
        scalar: bool,
        index: Option<u8>,
    },
    Sqdmull {
        mode: u8,
        scalar: bool,
        index: Option<u8>,
    }, // 0=mull, 1=mlal, 2=mlsl
    Sra {
        signed: bool,
        round: bool,
        shift: u8,
        scalar: bool,
    },
    RegShift {
        signed: bool,
        round: bool,
        sat: bool,
        scalar: bool,
    },
    ImmSatShift {
        signed_in: bool,
        signed_out: bool,
        shift: u8,
        scalar: bool,
    },
    SatShiftNarrow {
        signed_in: bool,
        signed_out: bool,
        round: bool,
        shift: u8,
        scalar: bool,
    },
    Abdl {
        signed: bool,
        acc: bool,
    },
    SatUnary {
        kind: u8,
        scalar: bool,
    }, // 0=sqabs, 1=sqneg, 2=suqadd, 3=usqadd
    ScalarArith {
        kind: u8,
    }, // 0=sub, 1=neg, 2=sqadd, 3=uqadd, 4=sqsub, 5=uqsub
    ScalarShiftImm {
        kind: u8,
        shift: u8,
    }, // 0=sshr,1=ushr,2=srshr,3=urshr,4=sli,5=sri
    ScalarCmp {
        kind: u8,
        zero: bool,
    }, // 0=eq,1=gt,2=ge,3=hi,4=hs,5=tst,6=le,7=lt
}

fn indexed_rm(w: u32, size: u8) -> Result<(u8, u8), DecodeFault> {
    let rm = (w >> 16) as u8 & 31;
    let h = ((w >> 11) & 1) as u8;
    let l = ((w >> 21) & 1) as u8;
    match size {
        1 => Ok((rm & 15, (h << 2) | (l << 1) | (rm >> 4))),
        2 => Ok((rm, (h << 1) | l)),
        _ => Err(DecodeFault::Undefined),
    }
}

fn decode_shift_imm(
    w: u32,
    scalar: bool,
    u: bool,
    q: bool,
) -> Result<Option<(IntExt2Op, u8)>, DecodeFault> {
    use IntExt2Op::*;
    let imm7 = ((w >> 16) & 0x7f) as u8;
    if imm7 < 8 {
        return if scalar {
            Err(DecodeFault::Undefined)
        } else {
            Ok(None)
        };
    }
    let bits = 1u8 << imm7.ilog2();
    let opc = (w >> 11) & 0x1f;
    let left = imm7 - bits;
    let right = bits - left;
    let check_scalar_q = || {
        if scalar && !q {
            Err(DecodeFault::Undefined)
        } else {
            Ok(())
        }
    };
    let check_vec = || {
        check_scalar_q()?;
        if !scalar && bits == 64 && !q {
            Err(DecodeFault::Undefined)
        } else {
            Ok(())
        }
    };
    let check_scalar64 = || {
        check_vec()?;
        if scalar && bits != 64 {
            Err(DecodeFault::Undefined)
        } else {
            Ok(())
        }
    };
    let res = match (u, opc) {
        (_, 0b00010) => {
            check_scalar64()?;
            (
                Sra {
                    signed: !u,
                    round: false,
                    shift: right,
                    scalar,
                },
                bits,
            )
        }
        (_, 0b00110) => {
            check_scalar64()?;
            (
                Sra {
                    signed: !u,
                    round: true,
                    shift: right,
                    scalar,
                },
                bits,
            )
        }
        (_, 0b01110) => {
            check_vec()?;
            (
                ImmSatShift {
                    signed_in: !u,
                    signed_out: !u,
                    shift: left,
                    scalar,
                },
                bits,
            )
        }
        (true, 0b01100) => {
            check_vec()?;
            (
                ImmSatShift {
                    signed_in: true,
                    signed_out: false,
                    shift: left,
                    scalar,
                },
                bits,
            )
        }
        (_, 0b10010 | 0b10011) | (true, 0b10000 | 0b10001) => {
            check_scalar_q()?;
            if bits >= 64 {
                return Err(DecodeFault::Undefined);
            }
            (
                SatShiftNarrow {
                    signed_in: !u || opc < 0b10010,
                    signed_out: !u,
                    round: opc & 1 != 0,
                    shift: right,
                    scalar,
                },
                bits,
            )
        }
        (_, 0b00000 | 0b00100) | (true, 0b01010 | 0b01000) if scalar => {
            check_scalar64()?;
            let (kind, shift) = match (u, opc) {
                (false, 0b00000) => (0, right),
                (true, 0b00000) => (1, right),
                (false, 0b00100) => (2, right),
                (true, 0b00100) => (3, right),
                (true, 0b01010) => (4, left),
                _ => (5, right),
            };
            (ScalarShiftImm { kind, shift }, 64)
        }
        _ if scalar => return Err(DecodeFault::Undefined),
        _ => return Ok(None),
    };
    Ok(Some(res))
}

pub(super) fn decode_int_ext2(w: u32) -> Result<Option<(IntExt2Op, u8, u8)>, DecodeFault> {
    use IntExt2Op::*;
    let q = w & (1 << 30) != 0;
    let u = w & (1 << 29) != 0;
    let scalar = w & (1 << 28) != 0;
    let size = ((w >> 22) & 3) as u8;
    let bits = 8u8 << size;
    let rm = (w >> 16) as u8 & 31;

    // Indexed-element saturating multiply family (vector & scalar).
    if w & 0x8f00_0400 == 0x0f00_0000 {
        let opc = (w >> 12) & 0xf;
        let op = match (u, opc) {
            (false, 0b1100) => Some((0u8, false)),
            (false, 0b1101) => Some((0u8, true)),
            (true, 0b1101) => Some((1u8, false)),
            (true, 0b1111) => Some((1u8, true)),
            (false, 0b1011) => Some((2u8, false)),
            (false, 0b0011) => Some((3u8, false)),
            (false, 0b0111) => Some((4u8, false)),
            _ => None,
        };
        if let Some((tag, flag)) = op {
            if scalar && !q {
                return Err(DecodeFault::Undefined);
            }
            let (eff_rm, idx) = indexed_rm(w, size)?;
            let kind = match tag {
                0 => Sqdmulh {
                    round: flag,
                    scalar,
                    index: Some(idx),
                },
                1 => Sqrdmla {
                    sub: flag,
                    scalar,
                    index: Some(idx),
                },
                2 => Sqdmull {
                    mode: 0,
                    scalar,
                    index: Some(idx),
                },
                3 => Sqdmull {
                    mode: 1,
                    scalar,
                    index: Some(idx),
                },
                _ => Sqdmull {
                    mode: 2,
                    scalar,
                    index: Some(idx),
                },
            };
            return Ok(Some((kind, bits, eff_rm)));
        }
    }

    // Immediate shifts (SSRA/USRA/SRSRA/URSRA, SQSHL/UQSHL/SQSHLU, SQSHRN/..., scalar shifts).
    if w & 0x8f80_0400 == 0x0f00_0400
        && let Some((op, width)) = decode_shift_imm(w, scalar, u, q)?
    {
        return Ok(Some((op, width, rm)));
    }

    // Three-different (vector & scalar): ADDHN/SUBHN, SQDMULL/SQDMLAL/SQDMLSL, SABDL/SABAL.
    if w & 0x8f20_0c00 == 0x0e20_0000 {
        let opc = (w >> 12) & 0xf;
        let op = match (scalar, u, opc) {
            (false, _, 0b0100) if size < 3 => Some(AddSubHn {
                sub: false,
                round: u,
            }),
            (false, _, 0b0110) if size < 3 => Some(AddSubHn {
                sub: true,
                round: u,
            }),
            (_, false, 0b1101) if matches!(size, 1 | 2) => Some(Sqdmull {
                mode: 0,
                scalar,
                index: None,
            }),
            (_, false, 0b1001) if matches!(size, 1 | 2) => Some(Sqdmull {
                mode: 1,
                scalar,
                index: None,
            }),
            (_, false, 0b1011) if matches!(size, 1 | 2) => Some(Sqdmull {
                mode: 2,
                scalar,
                index: None,
            }),
            (false, _, 0b0111) if size < 3 => Some(Abdl {
                signed: !u,
                acc: false,
            }),
            (false, _, 0b0101) if size < 3 => Some(Abdl {
                signed: !u,
                acc: true,
            }),
            (_, false, 0b1101 | 0b1001 | 0b1011) | (false, _, 0b0100..=0b0111) => {
                return Err(DecodeFault::Undefined);
            }
            _ => None,
        };
        if let Some(op) = op {
            if scalar && !q {
                return Err(DecodeFault::Undefined);
            }
            return Ok(Some((op, bits, rm)));
        }
    }

    // Three-same & three-same-extra (vector & scalar).
    if w & 0x8f20_0400 == 0x0e20_0400 {
        let opc = (w >> 11) & 0x1f;
        let op = match (scalar, u, opc) {
            (_, _, 0b10110) if matches!(size, 1 | 2) => Some(Sqdmulh {
                round: u,
                scalar,
                index: None,
            }),
            (_, _, 0b01010) if !scalar || size == 3 => Some(RegShift {
                signed: !u,
                round: true,
                sat: false,
                scalar,
            }),
            (true, _, 0b01010) => return Err(DecodeFault::Undefined),
            (_, _, 0b01001) => Some(RegShift {
                signed: !u,
                round: false,
                sat: true,
                scalar,
            }),
            (_, _, 0b01011) => Some(RegShift {
                signed: !u,
                round: true,
                sat: true,
                scalar,
            }),
            (true, _, 0b01000) if size == 3 => Some(RegShift {
                signed: !u,
                round: false,
                sat: false,
                scalar: true,
            }),
            (true, true, 0b10000) if size == 3 => Some(ScalarArith { kind: 0 }),
            (true, false, 0b00001) => Some(ScalarArith { kind: 2 }),
            (true, true, 0b00001) => Some(ScalarArith { kind: 3 }),
            (true, false, 0b00101) => Some(ScalarArith { kind: 4 }),
            (true, true, 0b00101) => Some(ScalarArith { kind: 5 }),
            (true, true, 0b10001) if size == 3 => Some(ScalarCmp {
                kind: 0,
                zero: false,
            }),
            (true, false, 0b00110) if size == 3 => Some(ScalarCmp {
                kind: 1,
                zero: false,
            }),
            (true, false, 0b00111) if size == 3 => Some(ScalarCmp {
                kind: 2,
                zero: false,
            }),
            (true, true, 0b00110) if size == 3 => Some(ScalarCmp {
                kind: 3,
                zero: false,
            }),
            (true, true, 0b00111) if size == 3 => Some(ScalarCmp {
                kind: 4,
                zero: false,
            }),
            (true, false, 0b10001) if size == 3 => Some(ScalarCmp {
                kind: 5,
                zero: false,
            }),
            (_, _, 0b10110)
            | (true, _, 0b01000 | 0b10001 | 0b00110 | 0b00111)
            | (true, true, 0b10000) => return Err(DecodeFault::Undefined),
            _ => None,
        };
        if let Some(op) = op {
            if (scalar && !q) || (!scalar && size == 3 && !q) {
                return Err(DecodeFault::Undefined);
            }
            return Ok(Some((op, bits, rm)));
        }
    }

    // SQRDMLAH / SQRDMLSH three-same-extra (U=1, bit 21=0, bit 10=1).
    if w & 0xaf20_f400 == 0x2e00_8400 && matches!(size, 1 | 2) {
        if scalar && !q {
            return Err(DecodeFault::Undefined);
        }
        return Ok(Some((
            Sqrdmla {
                sub: w & (1 << 11) != 0,
                scalar,
                index: None,
            },
            bits,
            rm,
        )));
    }

    // Two-register misc (SQABS/SQNEG/SUQADD/USQADD, scalar NEG & CMP #0).
    if w & 0x8f3f_0c00 == 0x0e20_0800 {
        let opc = (w >> 12) & 0x1f;
        let op = match (scalar, u, opc) {
            (_, false, 0b00111) => Some(SatUnary { kind: 0, scalar }),
            (_, true, 0b00111) => Some(SatUnary { kind: 1, scalar }),
            (_, false, 0b00011) => Some(SatUnary { kind: 2, scalar }),
            (_, true, 0b00011) => Some(SatUnary { kind: 3, scalar }),
            (true, true, 0b01011) if size == 3 => Some(ScalarArith { kind: 1 }),
            (true, false, 0b01001) if size == 3 => Some(ScalarCmp {
                kind: 0,
                zero: true,
            }),
            (true, false, 0b01000) if size == 3 => Some(ScalarCmp {
                kind: 1,
                zero: true,
            }),
            (true, true, 0b01000) if size == 3 => Some(ScalarCmp {
                kind: 2,
                zero: true,
            }),
            (true, true, 0b01001) if size == 3 => Some(ScalarCmp {
                kind: 6,
                zero: true,
            }),
            (true, false, 0b01010) if size == 3 => Some(ScalarCmp {
                kind: 7,
                zero: true,
            }),
            (true, true, 0b01011) | (true, _, 0b01000 | 0b01001) | (true, false, 0b01010) => {
                return Err(DecodeFault::Undefined);
            }
            _ => None,
        };
        if let Some(op) = op {
            if (scalar && !q) || (!scalar && size == 3 && !q) {
                return Err(DecodeFault::Undefined);
            }
            return Ok(Some((op, bits, rm)));
        }
    }

    Ok(None)
}
