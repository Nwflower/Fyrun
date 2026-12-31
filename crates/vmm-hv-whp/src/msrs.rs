//! Architectural MSR index to `WHV_REGISTER_NAME` mapping and MSR get/set.

use std::cell::Cell;
use vmm_contracts::{MsrEntry, VmmError};
use windows_sys::Win32::System::Hypervisor::*;

use crate::ffi::{Partition, RegValues, hv_err};

const IA32_SYSENTER_ESP: u32 = 0x175;
const IA32_SYSENTER_EIP: u32 = 0x176;

/// Maps an architectural MSR index to the WHP register that holds it.
///
/// WHP names no register for `IA32_MISC_ENABLE` (0x1A0) or the x2APIC MSR window. The hypervisor
/// answers those inside the guest, and local APIC state travels through the LAPIC blob.
fn register_for(index: u32) -> Option<WHV_REGISTER_NAME> {
    let offset = |base: WHV_REGISTER_NAME, first: u32| base + (index - first) as i32;
    Some(match index {
        0x10 => WHvX64RegisterTsc,
        0x1B => WHvX64RegisterApicBase,
        0x3B => WHvX64RegisterTscAdjust,
        0x48 => WHvX64RegisterSpecCtrl,
        0xE1 => WHvX64RegisterUmwaitControl,
        0xE7 => WHvX64RegisterMCount,
        0xE8 => WHvX64RegisterACount,
        0xFE => WHvX64RegisterMsrMtrrCap,
        0x122 => WHvX64RegisterTsxCtrl,
        0x174 => WHvX64RegisterSysenterCs,
        IA32_SYSENTER_ESP => WHvX64RegisterSysenterEsp,
        IA32_SYSENTER_EIP => WHvX64RegisterSysenterEip,
        0x1C4 => WHvX64RegisterXfd,
        0x1C5 => WHvX64RegisterXfdErr,
        // Variable-range MTRRs interleave base and mask; WHP keeps them in two register runs.
        0x200..=0x21F if index & 1 == 0 => {
            WHvX64RegisterMsrMtrrPhysBase0 + ((index - 0x200) / 2) as i32
        }
        0x200..=0x21F => WHvX64RegisterMsrMtrrPhysMask0 + ((index - 0x200) / 2) as i32,
        0x250 => WHvX64RegisterMsrMtrrFix64k00000,
        0x258 | 0x259 => offset(WHvX64RegisterMsrMtrrFix16k80000, 0x258),
        0x268..=0x26F => offset(WHvX64RegisterMsrMtrrFix4kC0000, 0x268),
        0x277 => WHvX64RegisterPat,
        0x2FF => WHvX64RegisterMsrMtrrDefType,
        0x6A0 => WHvX64RegisterUCet,
        0x6A2 => WHvX64RegisterSCet,
        0x6A4..=0x6A7 => offset(WHvX64RegisterPl0Ssp, 0x6A4),
        0x6A8 => WHvX64RegisterInterruptSspTableAddr,
        0x6E0 => WHvX64RegisterTscDeadline,
        0xD90 => WHvX64RegisterBndcfgs,
        0xDA0 => WHvX64RegisterXss,
        0xC000_0080 => WHvX64RegisterEfer,
        0xC000_0081 => WHvX64RegisterStar,
        0xC000_0082 => WHvX64RegisterLstar,
        0xC000_0083 => WHvX64RegisterCstar,
        0xC000_0084 => WHvX64RegisterSfmask,
        0xC000_0102 => WHvX64RegisterKernelGsBase,
        0xC000_0103 => WHvX64RegisterTscAux,
        _ => return None,
    })
}

fn named(op: &'static str, index: u32) -> Result<[WHV_REGISTER_NAME; 1], VmmError> {
    register_for(index)
        .map(|name| [name])
        .ok_or_else(|| hv_err(op, format!("WHP has no register for MSR {index:#x}")))
}

fn refused(op: &'static str, index: u32, hr: i32) -> VmmError {
    hv_err(op, format!("MSR {index:#x}: HRESULT=0x{hr:08x}"))
}

#[derive(Default)]
pub(crate) struct Sysenter {
    esp: Cell<Option<u64>>,
    eip: Cell<Option<u64>>,
}

impl Sysenter {
    fn slot(&self, index: u32) -> Option<&Cell<Option<u64>>> {
        match index {
            IA32_SYSENTER_ESP => Some(&self.esp),
            IA32_SYSENTER_EIP => Some(&self.eip),
            _ => None,
        }
    }

    fn read(&self, index: u32, native: u64) -> u64 {
        if let Some(slot) = self.slot(index)
            && let Some(full) = slot.get()
        {
            if native == u64::from(full as u32) {
                return full;
            }
            // A native guest write supersedes this shadow.
            slot.set(None);
        }
        native
    }
}

pub(crate) fn is_pointer(index: u32) -> bool {
    matches!(index, IA32_SYSENTER_ESP | IA32_SYSENTER_EIP)
}

/// Reads each MSR on its own so an error names the exact index the host refused.
pub(crate) fn get(
    part: &Partition,
    vcpu_id: u32,
    indices: &[u32],
    shadow: &Sysenter,
) -> Result<Vec<MsrEntry>, VmmError> {
    const OP: &str = "get MSR";
    indices
        .iter()
        .map(|&index| {
            let mut value = RegValues::default();
            let hr = part.try_get_regs(vcpu_id, &named(OP, index)?, &mut value);
            if hr < 0 {
                return Err(refused(OP, index, hr));
            }
            Ok(MsrEntry {
                index,
                value: shadow.read(index, value.u64_at(0)),
            })
        })
        .collect()
}

// A late TSC_ADJUST would shift an already restored TSC. Preserve relative
// ordering for the other registers and for duplicate writes to either MSR.
fn ordered(entries: &[MsrEntry]) -> impl Iterator<Item = &MsrEntry> {
    entries
        .iter()
        .filter(|e| e.index == 0x3b)
        .chain(entries.iter().filter(|e| e.index != 0x3b))
}

pub(crate) fn set(
    part: &Partition,
    vcpu_id: u32,
    entries: &[MsrEntry],
    shadow: &Sysenter,
) -> Result<(), VmmError> {
    const OP: &str = "set MSR";
    for &MsrEntry { index, value } in ordered(entries) {
        let name = named(OP, index)?;
        let write = |v| part.try_set_regs(vcpu_id, &name, &RegValues::from_u64s([v]));
        let hr = write(value);
        if let Some(slot) = shadow.slot(index) {
            let low = u64::from(value as u32);
            if hr < 0 && value != low && matches!(hr as u32, 0xc0350005 | 0x80070057) {
                let retry = write(low);
                if retry < 0 {
                    return Err(refused(OP, index, retry));
                }
                slot.set(Some(value));
            } else if hr < 0 {
                return Err(refused(OP, index, hr));
            } else {
                // Some hosts silently narrow a successful write.
                slot.set((low != value).then_some(value));
            }
        } else if hr < 0 {
            // A read-only register such as MTRRCAP may already match.
            let mut current = RegValues::default();
            if part.try_get_regs(vcpu_id, &name, &mut current) < 0 || current.u64_at(0) != value {
                return Err(refused(OP, index, hr));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mtrr_runs_map_to_their_registers() {
        assert_eq!(register_for(0x200), Some(WHvX64RegisterMsrMtrrPhysBase0));
        assert_eq!(register_for(0x201), Some(WHvX64RegisterMsrMtrrPhysMask0));
        assert_eq!(register_for(0x20E), Some(WHvX64RegisterMsrMtrrPhysBase7));
        assert_eq!(register_for(0x21F), Some(WHvX64RegisterMsrMtrrPhysMaskF));
        assert_eq!(register_for(0x259), Some(WHvX64RegisterMsrMtrrFix16kA0000));
        assert_eq!(register_for(0x26F), Some(WHvX64RegisterMsrMtrrFix4kF8000));
        assert_eq!(register_for(0x6A7), Some(WHvX64RegisterPl3Ssp));
    }

    #[test]
    fn unnamed_msrs_have_no_register() {
        for index in [0x1A0, 0x220, 0x251, 0x270, 0x802, 0xC000_0100] {
            assert_eq!(register_for(index), None, "{index:#x}");
        }
    }

    #[test]
    fn sysenter_shadows_are_distinct_and_follow_native_writes() {
        let s = Sysenter::default();
        s.esp.set(Some(0x1234_0000_8765_4321));
        assert_eq!(s.read(0x175, 0x8765_4321), 0x1234_0000_8765_4321);
        assert_eq!(s.read(0x176, 0x8765_4321), 0x8765_4321);
        assert_eq!(s.read(0x175, 5), 5);
        assert_eq!(s.read(0x175, 0x8765_4321), 0x8765_4321);
    }

    #[test]
    fn every_adjust_precedes_every_tsc() {
        let entries = [0x10, 0x175, 0x3b, 0x10, 0x3b].map(|index| MsrEntry { index, value: 0 });
        assert_eq!(
            ordered(&entries).map(|e| e.index).collect::<Vec<_>>(),
            [0x3b, 0x3b, 0x10, 0x175, 0x10]
        );
    }
}
