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
    fn direct_memory_rejects_unsupported_operands_even_after_a_valid_prefix() {
        const LOAD: u32 = 0xf940_0420; // LDR X0, [X1, #8]
        for (asm, word) in [
            ("LDR X0, [X2, #8]", 0xf940_0440),
            ("LDUR X0, [X1, #7]", 0xf840_7020),
            ("STUR X2, [X1, #1]", 0xf800_1022),
            ("LDR X0, [SP]", 0xf940_03e0),
            ("STR X2, [SP]", 0xf900_03e2),
            ("LDR X0, [X1], #8", 0xf840_8420),
            ("STR X2, [X1, #8]!", 0xf800_8c22),
            ("LDR X1, [X1]", 0xf940_0021), // would overwrite the invariant base
            ("LDR X6, [X1]", 0xf940_0026), // outside the live register set
            ("LDR XZR, [X1]", 0xf940_003f),
            ("LDP X0, X2, [X1]", 0xa940_0820),
            ("LDXR X0, [X1]", 0xc85f_7c20),
            ("LDTR X0, [X1]", 0xf840_0820),
            ("LDR Q0, [X1]", 0x3dc0_0020),
            ("UDF #0", 0),
        ] {
            for words in [&[word][..], &[LOAD, word][..]] {
                assert!(
                    matches!(lower_memory(0, words), Err(VmmError::Unsupported(_))),
                    "{asm} ({word:#010x}) in {words:x?}"
                );
            }
        }
        assert!(lower_memory(u64::MAX - 3, &[LOAD; 2]).is_err());
    }

    #[test]
    fn aligned_unscaled_access_and_store_of_the_base_are_supported() {
        let words = [
            0xf840_8020, // LDUR X0, [X1, #8]
            0xf800_8022, // STUR X2, [X1, #8]
            0xf900_0021, // STR X1, [X1] reads the base without changing it
        ];
        let block = lower_memory(0x1000, &words).unwrap();
        assert_eq!(block.sites.len(), words.len());
        for (i, site) in block.sites.iter().enumerate() {
            assert_eq!(site.pc, 0x1000 + 4 * i as u64);
            assert_eq!(site.write, i != 0);
            assert_eq!(site.displacement, [8, 8, 0][i]);
        }
    }
}
