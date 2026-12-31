use super::{DecodeFault, Instruction};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IntExt {
    pub op: ExtOp,
    pub rd: u8,
    pub rn: u8,
    pub rm: u8,
    pub width: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtOp {
    Div { signed: bool },
    Shift(u8),
    Reverse(u8),
    Count { signed: bool },
    Extract(u8),
    Carry { sub: bool, flags: bool },
    Compare { sub: bool, imm: bool, cond: u8 },
    Long { signed: bool, sub: bool, ra: u8 },
    High { signed: bool },
    Crc { castagnoli: bool, bytes: u8 },
}

pub(super) fn decode(w: u32) -> Result<Instruction, DecodeFault> {
    use ExtOp::*;
    let sf = w >> 31 != 0;
    let width = if sf { 64 } else { 32 };
    let sub = w & (1 << 30) != 0;
    let code = (w >> 10) as u8 & 63;
    let rm = (w >> 16) as u8 & 31;
    if w & 0xffe0_fc00 == 0x9ac0_3000 {
        return Ok(crate::IsaExt::Pacga {
            rd: w as u8 & 31,
            rn: (w >> 5) as u8 & 31,
            rm,
        }
        .into());
    }
    let op = match w {
        _ if w & 0x7fe0_0000 == 0x1ac0_0000 => match code {
            2 | 3 => Div { signed: code == 3 },
            8..=11 => Shift(code & 3),
            16..=23 if sf == (code & 3 == 3) => Crc {
                castagnoli: code & 4 != 0,
                bytes: 1 << (code & 3),
            },
            16..=23 => return Err(DecodeFault::Undefined),
            _ => return Err(DecodeFault::Unimplemented),
        },
        _ if w & 0x7fff_0000 == 0x5ac0_0000 => match code {
            0..=2 => Reverse(code),
            3 if sf => Reverse(3),
            3 => return Err(DecodeFault::Undefined),
            4 | 5 => Count { signed: code == 5 },
            _ => return Err(DecodeFault::Unimplemented),
        },
        _ if w & 0x7fa0_0000 == 0x1380_0000 => {
            if (w & (1 << 22) != 0) != sf || code >= width {
                return Err(DecodeFault::Undefined);
            }
            Extract(code)
        }
        _ if w & 0x1fe0_fc00 == 0x1a00_0000 => Carry {
            sub,
            flags: w & (1 << 29) != 0,
        },
        _ if w & 0x3fe0_0410 == 0x3a40_0000 => Compare {
            sub,
            imm: code & 2 != 0,
            cond: code >> 2,
        },
        _ if w & 0xff60_0000 == 0x9b20_0000 => Long {
            signed: w & (1 << 23) == 0,
            sub: code & 32 != 0,
            ra: code & 31,
        },
        _ if w & 0xff60_fc00 == 0x9b40_7c00 => High {
            signed: w & (1 << 23) == 0,
        },
        _ => return Err(DecodeFault::Unimplemented),
    };
    Ok(Instruction::IntExt(IntExt {
        op,
        rd: w as u8 & 31,
        rn: (w >> 5) as u8 & 31,
        rm,
        width,
    }))
}
