//! Direct-memory lowering for isolated monitor experiments. Never execute these
//! bytes in the host process. The caller owns the guest page tables and must
//! establish aligned Normal memory, untagged addresses and a matching ABI.
use crate::emit_x64::{Encoder, Reg, Reg::*};
use fyrun_arm64::{Index, Instruction, Operand, decode};
use fyrun_types::VmmError;

mod mixed;
mod runtime;
pub use mixed::{FLAGS_OFFSET, MixedBlock, Recovery, lower_mixed, register_offset};
pub use runtime::{RamAccess, RuntimeBlock, lower_runtime};

/// X0..X5 remain live across faults. The monitor owns all other host GPRs.
const LIVE: [Reg; 6] = [R11, Di, Si, R12, R13, R14];

#[derive(Debug, PartialEq, Eq)]
pub struct FaultSite {
    pub offset: usize,
    pub pc: u64,
    pub write: bool,
    pub displacement: i32,
}

pub struct MemoryBlock {
    pub code: Vec<u8>,
    pub sites: Vec<FaultSite>,
}

/// Lower only non-writeback 64-bit LDR/STR with X1 as the invariant
/// base. A faulting MOV commits no register changes before the retry.
pub fn lower_memory(pc: u64, words: &[u32]) -> Result<MemoryBlock, VmmError> {
    if pc & 3 != 0 || !(1..=64).contains(&words.len()) {
        return Err(VmmError::InvalidConfig(
            "invalid monitor block bounds".into(),
        ));
    }
    let mut out = Encoder::default();
    let mut sites = Vec::with_capacity(words.len());
    for (i, &word) in words.iter().enumerate() {
        let bad = || VmmError::Unsupported("unsupported direct memory instruction");
        let Ok(Instruction::Memory(t)) = decode(word) else {
            return Err(bad());
        };
        let Operand::Immediate(imm) = t.offset else {
            return Err(bad());
        };
        let displacement = i32::try_from(imm).map_err(|_| bad())?;
        if t.rn != 1
            || t.bytes != 8
            || t.vector
            || t.signed
            || t.second.is_some()
            || t.index != Index::Offset
            || (t.load && t.rt == 1)
            || imm & 7 != 0
        {
            return Err(bad());
        }
        let reg = *LIVE.get(usize::from(t.rt)).ok_or_else(bad)?;
        sites.push(FaultSite {
            offset: out.label(),
            pc: pc.checked_add(i as u64 * 4).ok_or_else(bad)?,
            write: !t.load,
            displacement,
        });
        if t.load {
            out.load(reg, Di, displacement, 8, false);
        } else {
            out.store(Di, displacement, reg, 8);
        }
    }
    Ok(MemoryBlock {
        code: out.bytes,
        sites,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_sites_follow_variable_width_host_instructions() {
        let block = lower_memory(0x8000, &[0xf9408020, 0xf9000822]).unwrap();
        assert_eq!(block.sites[1].offset, 7);
        assert_eq!(block.sites[1].pc, 0x8004);
        assert_eq!(block.sites[0].displacement, 256);
        assert!(block.sites[1].write);
        assert_eq!(block.code.len(), 11);
    }

    #[test]
    fn unsupported_inputs_cannot_yield_partial_code() {
        for word in [
            0xf9400021, 0xf94003e0, 0xf940003f, 0xf8408420, 0xa9400820, 0xc85f7c20, 0xf8400820,
            0x3dc00020, 0,
        ] {
            assert!(lower_memory(0, &[0xf9400420, word]).is_err(), "{word:#x}");
        }
        assert!(lower_memory(u64::MAX - 3, &[0xf9400420; 2]).is_err());
    }
}
