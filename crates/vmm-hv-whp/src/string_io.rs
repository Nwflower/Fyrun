//! Partial retirement of an interrupted `REP` string instruction.
//!
//! `WHvEmulator` runs a whole `REP` string in one call and commits registers only at its end. When
//! a handler ends the exit part-way (say `Control(Stop)` on the fifth element of a FIFO read), the
//! elements already transferred must be retired, or a resume transfers them again.
//!
//! An element is complete once its destination is stored: memory for `INS`, `MOVS`, and `STOS`,
//! the port for `OUTS`. That store is the only write such an instruction makes, so the bytes
//! written give the element count, whatever the source was and however a store was split.

use windows_sys::Win32::System::Hypervisor::*;

const INFO_IS_WRITE: u32 = 1 << 0;
const INFO_STRING_OP: u32 = 1 << 4;
const INFO_REP_PREFIX: u32 = 1 << 5;
const EXEC_EFER_LMA: u16 = 1 << 4;
const CS_LONG: u16 = 1 << 13;
const CS_DEFAULT_BIG: u16 = 1 << 14;
const RFLAGS_DF: u64 = 1 << 10;

/// Registers a retired element moves, in the order [`RepString::advance`] takes them.
pub(crate) const STRING_REGS: [WHV_REGISTER_NAME; 3] =
    [WHvX64RegisterRcx, WHvX64RegisterRsi, WHvX64RegisterRdi];

/// A `REP INS`, `OUTS`, `MOVS`, or `STOS` and what each of its elements changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RepString {
    element_bytes: u64,
    moves_rsi: bool,
    moves_rdi: bool,
    address_bits: u32,
    backward: bool,
}

impl RepString {
    /// Describes the string instruction of a port exit.
    pub(crate) fn from_io(
        vp: &WHV_VP_EXIT_CONTEXT,
        io: &WHV_X64_IO_PORT_ACCESS_CONTEXT,
    ) -> Option<Self> {
        // SAFETY: `AsUINT32` is the raw view of a fully initialized bitfield union.
        let info = unsafe { io.AccessInfo.AsUINT32 };
        if info & INFO_STRING_OP == 0 || info & INFO_REP_PREFIX == 0 {
            return None;
        }
        let code = Code::decode(vp, &io.InstructionBytes, io.InstructionByteCount);
        let is_outs = info & INFO_IS_WRITE != 0;
        Some(Self {
            element_bytes: u64::from((info >> 1) & 0x7),
            moves_rsi: is_outs,
            moves_rdi: !is_outs,
            address_bits: code.address_bits(),
            backward: vp.Rflags & RFLAGS_DF != 0,
        })
    }

    /// Recognizes `REP MOVS` and `REP STOS` in the instruction bytes of a memory exit.
    pub(crate) fn from_memory(
        vp: &WHV_VP_EXIT_CONTEXT,
        access: &WHV_MEMORY_ACCESS_CONTEXT,
    ) -> Option<Self> {
        let code = Code::decode(vp, &access.InstructionBytes, access.InstructionByteCount);
        let opcode = code.opcode.filter(|_| code.rep)?;
        let moves_rsi = match opcode {
            0xA4 | 0xA5 => true,
            0xAA | 0xAB => false,
            _ => return None,
        };
        Some(Self {
            element_bytes: if opcode & 1 == 0 {
                1
            } else {
                code.operand_bytes()
            },
            moves_rsi,
            moves_rdi: true,
            address_bits: code.address_bits(),
            backward: vp.Rflags & RFLAGS_DF != 0,
        })
    }

    /// Moves `[RCX, RSI, RDI]` past the elements whose `written` destination bytes are complete.
    /// Returns `None` when no element is.
    pub(crate) fn advance(&self, written: u64, [rcx, rsi, rdi]: [u64; 3]) -> Option<[u64; 3]> {
        let elements = written.checked_div(self.element_bytes).filter(|&n| n > 0)?;
        let bytes = elements.wrapping_mul(self.element_bytes);
        let step = if self.backward {
            bytes.wrapping_neg()
        } else {
            bytes
        };
        let moved = |applies: bool, pointer: u64| {
            if applies {
                add(pointer, step, self.address_bits)
            } else {
                pointer
            }
        };
        Some([
            add(rcx, elements.wrapping_neg(), self.address_bits),
            moved(self.moves_rsi, rsi),
            moved(self.moves_rdi, rdi),
        ])
    }
}

/// Adds within the instruction's address size: 32-bit results zero-extend, 16-bit ones merge.
fn add(value: u64, delta: u64, bits: u32) -> u64 {
    let sum = value.wrapping_add(delta);
    match bits {
        64 => sum,
        32 => sum & 0xFFFF_FFFF,
        _ => (value & !0xFFFF) | (sum & 0xFFFF),
    }
}

/// Prefixes and opcode of an instruction, with the code segment's defaults.
#[derive(Default)]
struct Code {
    long: bool,
    big: bool,
    address_override: bool,
    operand_override: bool,
    rep: bool,
    rex_w: bool,
    opcode: Option<u8>,
}

impl Code {
    fn decode(vp: &WHV_VP_EXIT_CONTEXT, bytes: &[u8; 16], count: u8) -> Self {
        // SAFETY: both unions are fully initialized raw bitfield views.
        let (exec, cs) = unsafe { (vp.ExecutionState.AsUINT16, vp.Cs.Anonymous.Attributes) };
        let mut code = Self {
            long: exec & EXEC_EFER_LMA != 0 && cs & CS_LONG != 0,
            big: cs & CS_DEFAULT_BIG != 0,
            ..Self::default()
        };
        for &byte in bytes.iter().take(usize::from(count)) {
            match byte {
                0x67 => code.address_override = true,
                0x66 => code.operand_override = true,
                0xF2 | 0xF3 => code.rep = true,
                0x26 | 0x2E | 0x36 | 0x3E | 0x64 | 0x65 | 0xF0 => {}
                // A REX prefix only counts directly before the opcode.
                0x40..=0x4F if code.long => {
                    code.rex_w = byte & 0x8 != 0;
                    continue;
                }
                opcode => {
                    code.opcode = Some(opcode);
                    break;
                }
            }
            code.rex_w = false;
        }
        code
    }

    fn address_bits(&self) -> u32 {
        match (self.long, self.big != self.address_override) {
            (true, _) if self.address_override => 32,
            (true, _) => 64,
            (false, true) => 32,
            (false, false) => 16,
        }
    }

    fn operand_bytes(&self) -> u64 {
        if self.rex_w {
            8
        } else if (self.long || self.big) != self.operand_override {
            4
        } else {
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LONG: (u16, bool) = (CS_LONG, true);
    const PROTECTED: (u16, bool) = (CS_DEFAULT_BIG, false);
    const REAL: (u16, bool) = (0x9B, false);
    const REP: u32 = INFO_STRING_OP | INFO_REP_PREFIX;
    const REGS: [u64; 3] = [10, 0x1_0000_0000, 0x1234_FFFE];

    fn vp((cs, lma): (u16, bool), rflags: u64) -> WHV_VP_EXIT_CONTEXT {
        let mut vp = WHV_VP_EXIT_CONTEXT {
            Rflags: rflags,
            ..Default::default()
        };
        vp.ExecutionState.AsUINT16 = if lma { EXEC_EFER_LMA } else { 0 };
        vp.Cs.Anonymous.Attributes = cs;
        vp
    }

    fn padded(bytes: &[u8]) -> [u8; 16] {
        let mut out = [0x90; 16];
        out[..bytes.len()].copy_from_slice(bytes);
        out
    }

    fn io(mode: (u16, bool), rflags: u64, info: u32, bytes: &[u8]) -> Option<RepString> {
        let mut io = WHV_X64_IO_PORT_ACCESS_CONTEXT {
            InstructionByteCount: bytes.len() as u8,
            InstructionBytes: padded(bytes),
            ..Default::default()
        };
        io.AccessInfo.AsUINT32 = info;
        RepString::from_io(&vp(mode, rflags), &io)
    }

    fn memory(mode: (u16, bool), bytes: &[u8]) -> Option<RepString> {
        let access = WHV_MEMORY_ACCESS_CONTEXT {
            InstructionByteCount: 16,
            InstructionBytes: padded(bytes),
            ..Default::default()
        };
        RepString::from_memory(&vp(mode, 0), &access)
    }

    fn after(rep: Option<RepString>, written: u64) -> Option<[u64; 3]> {
        rep.expect("REP string").advance(written, REGS)
    }

    #[test]
    fn long_mode_outs_moves_rsi_and_honours_direction() {
        let info = REP | INFO_IS_WRITE | 4 << 1;
        let forward = io(LONG, 0, info, &[0xF3, 0x6F]);
        assert_eq!(after(forward, 12), Some([7, 0x1_0000_000C, REGS[2]]));
        let backward = io(LONG, RFLAGS_DF, info, &[0xF3, 0x6F]);
        assert_eq!(after(backward, 4), Some([9, 0xFFFF_FFFC, REGS[2]]));
    }

    #[test]
    fn real_mode_ins_wraps_in_sixteen_bits() {
        let info = REP | 1 << 1;
        let plain = io(REAL, 0, info, &[0xF3, 0x6C]);
        assert_eq!(after(plain, 4), Some([6, REGS[1], 0x1234_0002]));
        let wide = io(REAL, 0, info, &[0x67, 0xF3, 0x6C]);
        assert_eq!(after(wide, 4), Some([6, REGS[1], 0x1235_0002]));
    }

    #[test]
    fn an_element_with_a_partial_store_is_not_complete() {
        let words = io(LONG, 0, REP | 2 << 1, &[0x66, 0xF3, 0x6D]);
        assert_eq!(after(words, 0), None);
        assert_eq!(after(words, 1), None);
        assert_eq!(after(words, 5), Some([8, REGS[1], REGS[2] + 4]));
        assert_eq!(io(LONG, 0, 1 << 1, &[0xEC]), None, "not a string");
        assert_eq!(io(LONG, 0, INFO_STRING_OP | 1 << 1, &[0x6C]), None);
    }

    #[test]
    fn memory_strings_are_sized_by_opcode_prefix_and_mode() {
        let shape = |rep: Option<RepString>| {
            rep.map(|r| (r.element_bytes, r.moves_rsi, r.moves_rdi, r.address_bits))
        };
        for (mode, bytes, want) in [
            (LONG, &[0xF3, 0xA4][..], (1, true, true, 64)),
            (LONG, &[0xF3, 0xA5], (4, true, true, 64)),
            (LONG, &[0xF3, 0x48, 0xA5], (8, true, true, 64)),
            (LONG, &[0x66, 0xF3, 0xAB], (2, false, true, 64)),
            (LONG, &[0x67, 0xF3, 0xAA], (1, false, true, 32)),
            (LONG, &[0x48, 0xF3, 0xAB], (4, false, true, 64)),
            (PROTECTED, &[0xF3, 0xAB], (4, false, true, 32)),
            (PROTECTED, &[0x67, 0x66, 0xF3, 0xA5], (2, true, true, 16)),
            (REAL, &[0xF3, 0xA5], (2, true, true, 16)),
            (REAL, &[0x66, 0xF3, 0xA5], (4, true, true, 16)),
        ] {
            assert_eq!(shape(memory(mode, bytes)), Some(want), "{bytes:02x?}");
        }
        // Without REP, a non-string, a compare, and REP INC (0x48 is an opcode outside long mode).
        for bytes in [&[0xA4][..], &[0xF3, 0x89, 0x03], &[0xF3, 0xA6]] {
            assert_eq!(memory(LONG, bytes), None, "{bytes:02x?}");
        }
        assert_eq!(memory(PROTECTED, &[0xF3, 0x48, 0xA5]), None);
    }
}
