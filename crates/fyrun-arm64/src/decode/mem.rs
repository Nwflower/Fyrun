use super::{
    AtomicInsn, AtomicOp, DecodeFault, ExclusiveInsn, Index, Instruction, Operand, Transfer, sign,
};

fn decode_exclusive_or_atomic(w: u32) -> Result<Option<Instruction>, DecodeFault> {
    let size = (w >> 30) as u8;
    let bytes = 1u8 << size;
    let rt = w as u8 & 31;
    let rn = (w >> 5) as u8 & 31;
    let rs = (w >> 16) as u8 & 31;
    if w & 0x3fa0_0000 == 0x0820_0000 {
        let rt2 = (w >> 10) as u8 & 31;
        let kind = if size < 2 {
            if rt2 != 31 || rt & 1 != 0 || rs & 1 != 0 {
                return Err(DecodeFault::Undefined);
            }
            PairKind::Cas
        } else if w & (1 << 22) != 0 {
            if rs != 31 {
                return Err(DecodeFault::Undefined);
            }
            PairKind::Load
        } else {
            PairKind::Store
        };
        return Ok(Some(Instruction::AtomicPair(Pair {
            rt,
            rt2: if size < 2 { rt + 1 } else { rt2 },
            rn,
            rs,
            bytes: 8 << (size & 1),
            kind,
        })));
    }
    // LDXR / LDAXR / LDXRB / LDXRH (8/16/32/64-bit)
    if w & 0x3fff_7c00 == 0x085f_7c00 {
        return Ok(Some(Instruction::Exclusive(ExclusiveInsn {
            rt,
            rn,
            rs: 31,
            bytes,
            load: true,
            acquire: w & (1 << 15) != 0,
            release: false,
        })));
    }
    // STXR / STLXR / STXRB / STXRH (8/16/32/64-bit)
    if w & 0x3fe0_7c00 == 0x0800_7c00 {
        return Ok(Some(Instruction::Exclusive(ExclusiveInsn {
            rt,
            rn,
            rs,
            bytes,
            load: false,
            acquire: false,
            release: w & (1 << 15) != 0,
        })));
    }
    // LSE CAS / CASB / CASH (+ A/L/AL variants, 8/16/32/64-bit)
    if w & 0x3fa0_7c00 == 0x08a0_7c00 {
        return Ok(Some(Instruction::Atomic(AtomicInsn {
            op: AtomicOp::Cas,
            rs,
            rn,
            rt,
            bytes,
            acquire: w & (1 << 22) != 0,
            release: w & (1 << 15) != 0,
        })));
    }
    // LSE LDADD / LDCLR / LDEOR / LDSET / SWP (+ B/H and A/L/AL variants, 8/16/32/64-bit)
    if w & 0x3f20_0c00 == 0x3820_0000 {
        let op = match (w >> 12) & 0xf {
            0 => AtomicOp::LdAdd,
            1 => AtomicOp::LdClr,
            2 => AtomicOp::LdEor,
            3 => AtomicOp::LdSet,
            code @ 4..=7 => {
                return Ok(Some(
                    crate::IsaExt::AtomicExtrema {
                        rs,
                        rt,
                        rn,
                        bytes,
                        signed: code & 2 == 0,
                        min: code & 1 != 0,
                        acquire: rt != 31 && w & (1 << 23) != 0,
                        release: w & (1 << 22) != 0,
                    }
                    .into(),
                ));
            }
            8 => AtomicOp::Swp,
            _ => return Ok(None),
        };
        return Ok(Some(Instruction::Atomic(AtomicInsn {
            op,
            rs,
            rn,
            rt,
            bytes,
            acquire: w & (1 << 23) != 0,
            release: w & (1 << 22) != 0,
        })));
    }
    Ok(None)
}

pub(super) fn decode(w: u32) -> Result<Instruction, DecodeFault> {
    use DecodeFault::*;
    if let Some(insn) = decode_exclusive_or_atomic(w)? {
        return Ok(insn);
    }
    let vector = w & (1 << 26) != 0;
    let size = (w >> 30) as u8;
    let opc = (w >> 22) as u8 & 3;
    let mut t = Transfer {
        rt: w as u8 & 31,
        rn: (w >> 5) as u8 & 31,
        second: None,
        bytes: 1 << size,
        load: opc != 0,
        signed: false,
        vector,
        offset: Operand::Immediate(0),
        index: Index::Offset,
    };
    if w & 0xff20_0400 == 0xf820_0400 {
        let imm = ((w >> 13) & 0x200) | ((w >> 12) & 0x1ff);
        return Ok(crate::IsaExt::PauthLoad {
            rt: t.rt,
            rn: t.rn,
            offset: sign(imm.into(), 10) << 3,
            writeback: w & (1 << 11) != 0,
            key_b: w & (1 << 23) != 0,
        }
        .into());
    }
    if w & 0x3fff_fc00 == 0x38bf_c000 {
        return Ok(crate::IsaExt::RcpcMem {
            transfer: t,
            narrow: false,
        }
        .into());
    }
    if w & 0x3f20_0c00 == 0x1900_0000 {
        if (opc == 3 && size >= 2) || (opc == 2 && size == 3) {
            return Err(Undefined);
        }
        t.signed = opc >= 2;
        t.offset = Operand::Immediate(sign((w >> 12).into(), 9));
        return Ok(crate::IsaExt::RcpcMem {
            transfer: t,
            narrow: opc == 3,
        }
        .into());
    }
    if w & 0xbf20_0000 == 0x0c00_0000 || w & 0xbf00_0000 == 0x0d00_0000 {
        return structure(w, t.rn, t.rt);
    }
    if w & 0x3b00_0000 == 0x1800_0000 {
        if size == 3 {
            return Err(if vector { Undefined } else { Unimplemented });
        }
        t.bytes = if vector {
            4 << size
        } else if size == 1 {
            8
        } else {
            4
        };
        t.signed = !vector && size == 2;
        t.load = true;
        return Ok(Instruction::MemExt(MemExt::Literal(
            t,
            sign((w >> 5).into(), 19) << 2,
        )));
    }
    if w & 0x3a00_0000 == 0x2800_0000 {
        if size == 3 {
            return Err(Undefined);
        }
        if vector {
            // Vector LDP/STP: size 0 = S (4B), 1 = D (8B), 2 = Q (16B).
            t.bytes = 4 << size;
        } else if size == 1 {
            return Err(Unimplemented);
        } else {
            t.bytes = 4 << (size >> 1);
        }
        t.load = opc & 1 != 0;
        t.second = Some((w >> 10) as u8 & 31);
        t.index = match (w >> 23) & 3 {
            1 => Index::Post,
            3 => Index::Pre,
            _ => Index::Offset,
        };
        t.offset = Operand::Immediate(sign((w >> 15).into(), 7).wrapping_mul(t.bytes.into()));
    } else if w & 0x3a00_0000 == 0x3800_0000 {
        if vector {
            if opc >= 2 {
                if size != 0 {
                    return Err(Undefined);
                }
                t.bytes = 16;
                t.load = opc == 3;
            } else {
                // Scalar B (0), H (1), S (2), D (3) FP/SIMD load/store.
                t.bytes = 1 << size;
                t.load = opc == 1;
            }
        } else if opc >= 2 {
            match (opc, size) {
                (2, 0..=2) | (3, 0..=1) => t.signed = true,
                (3, 2..) => return Err(Undefined),
                _ => return Err(Unimplemented),
            }
        }
        t.offset = if w & (1 << 24) != 0 {
            Operand::Immediate(u64::from(w >> 10 & 4095) * u64::from(t.bytes))
        } else if w & (1 << 21) != 0 {
            if w >> 10 & 3 != 2 {
                return Err(Unimplemented);
            }
            let option = (w >> 13) as u8 & 7;
            if option & 2 == 0 {
                return Err(Undefined);
            }
            Operand::Extended {
                reg: (w >> 16) as u8 & 31,
                option,
                amount: if w & (1 << 12) != 0 {
                    t.bytes.trailing_zeros() as u8
                } else {
                    0
                },
            }
        } else {
            t.index = match w >> 10 & 3 {
                0 => Index::Offset,
                1 => Index::Post,
                3 => Index::Pre,
                _ => return Err(Unimplemented),
            };
            Operand::Immediate(sign((w >> 12).into(), 9))
        };
    } else {
        return Err(Unimplemented);
    }
    if t.signed && size < 2 {
        return Ok(Instruction::MemExt(MemExt::Signed(t, opc == 3)));
    }
    if t.second.is_some() && (w >> 23) & 3 == 0 {
        return Ok(Instruction::MemExt(MemExt::NonTemporal(t)));
    }
    Ok(Instruction::Memory(t))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairKind {
    Load,
    Store,
    Cas,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pair {
    pub rt: u8,
    pub rt2: u8,
    pub rn: u8,
    pub rs: u8,
    pub bytes: u8,
    pub kind: PairKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemExt {
    /// Typed slow exit while the JIT profile exhaustively matches Instruction.
    IsaExt(crate::IsaExt),
    Signed(Transfer, bool),
    NonTemporal(Transfer),
    Literal(Transfer, u64),
    Structure {
        load: bool,
        rt: u8,
        rn: u8,
        post: Option<u8>,
        count: u8,
        bytes: u8,
        elem: u8,
        lane: Option<u8>,
        interleaved: bool,
        replicate: bool,
    },
}

fn structure(w: u32, rn: u8, rt: u8) -> Result<Instruction, DecodeFault> {
    use DecodeFault::*;
    let post = w & (1 << 23) != 0;
    let rm = (w >> 16) as u8 & 31;
    if !post && rm != 0 {
        return Err(Undefined);
    }
    let q = (w >> 30) as u8 & 1;
    let size = (w >> 10) as u8 & 3;
    let mut interleaved = false;
    let mut replicate = false;
    let (count, bytes, elem, lane) = if w & (1 << 24) == 0 {
        let count = match w >> 12 & 15 {
            7 => 1,
            10 => 2,
            6 => 3,
            2 => 4,
            op @ (0 | 4 | 8) => {
                if q == 0 && size == 3 {
                    return Err(Undefined);
                }
                interleaved = true;
                4 - op as u8 / 4
            }
            _ => return Err(Unimplemented),
        };
        (count, 8 << q, 1 << size, None)
    } else if (w >> 14) & 3 == 3 {
        if w & (1 << 22) == 0 || w & (1 << 12) != 0 {
            return Err(Undefined);
        }
        replicate = true;
        let count = 1 + ((w >> 21) & 1) + ((w >> 12) & 2);
        (count as u8, 8 << q, 1 << size, None)
    } else {
        if w & (1 << 21) != 0 {
            return Err(Unimplemented);
        }
        let s = (w >> 12) as u8 & 1;
        let index = (q << 3) | (s << 2) | size;
        let scale = match (w >> 13) & 7 {
            0 => 0,
            2 if size & 1 == 0 => 1,
            4 if size == 0 => 2,
            4 if size == 1 && s == 0 => 3,
            2 | 4 => return Err(Undefined),
            _ => return Err(Unimplemented),
        };
        (1, 1 << scale, 1 << scale, Some(index >> scale))
    };
    Ok(Instruction::MemExt(MemExt::Structure {
        load: w & (1 << 22) != 0,
        rt,
        rn,
        post: post.then_some(rm),
        count,
        bytes,
        elem,
        lane,
        interleaved,
        replicate,
    }))
}
