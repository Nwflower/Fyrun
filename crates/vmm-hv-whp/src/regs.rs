//! Core, segment, control, activity, XSAVE, and local APIC state of one vCPU.

use crate::caps::optional_exports;
use std::{ffi::c_void, ptr::null_mut};

use vmm_contracts::{
    VmmError, X86CoreRegs, X86SegmentReg, X86SpecialRegs, X86TableReg, X86VcpuRunState,
};
use windows_sys::Win32::System::Hypervisor::*;

use crate::ffi::{HR_INSUFFICIENT_BUFFER, Partition, RegValues, hr_err, hv_err, reg64};
use crate::interrupt::{HALT_SUSPEND, STARTUP_SUSPEND};

/// RFLAGS bit 1 is always set on hardware; WHP refuses to enter a vCPU without it.
const RFLAGS_ALWAYS_SET: u64 = 1 << 1;

const CORE: [WHV_REGISTER_NAME; 18] = [
    WHvX64RegisterRax,
    WHvX64RegisterRbx,
    WHvX64RegisterRcx,
    WHvX64RegisterRdx,
    WHvX64RegisterRsi,
    WHvX64RegisterRdi,
    WHvX64RegisterRbp,
    WHvX64RegisterRsp,
    WHvX64RegisterR8,
    WHvX64RegisterR9,
    WHvX64RegisterR10,
    WHvX64RegisterR11,
    WHvX64RegisterR12,
    WHvX64RegisterR13,
    WHvX64RegisterR14,
    WHvX64RegisterR15,
    WHvX64RegisterRip,
    WHvX64RegisterRflags,
];

/// Commit CR4.OSXSAVE and the other control registers before XCR0.
const SPECIAL: [WHV_REGISTER_NAME; 17] = [
    WHvX64RegisterApicBase,
    WHvX64RegisterEfer,
    WHvX64RegisterCr0,
    WHvX64RegisterCr2,
    WHvX64RegisterCr3,
    WHvX64RegisterCr4,
    WHvX64RegisterCr8,
    WHvX64RegisterCs,
    WHvX64RegisterDs,
    WHvX64RegisterEs,
    WHvX64RegisterFs,
    WHvX64RegisterGs,
    WHvX64RegisterSs,
    WHvX64RegisterLdtr,
    WHvX64RegisterTr,
    WHvX64RegisterGdtr,
    WHvX64RegisterIdtr,
];

pub(crate) fn get_core(part: &Partition, vcpu_id: u32) -> Result<X86CoreRegs, VmmError> {
    let v = part.get_regs("get core registers", vcpu_id, &CORE)?;
    let r = |i| v.u64_at(i);
    Ok(X86CoreRegs {
        rax: r(0),
        rbx: r(1),
        rcx: r(2),
        rdx: r(3),
        rsi: r(4),
        rdi: r(5),
        rbp: r(6),
        rsp: r(7),
        r8: r(8),
        r9: r(9),
        r10: r(10),
        r11: r(11),
        r12: r(12),
        r13: r(13),
        r14: r(14),
        r15: r(15),
        rip: r(16),
        rflags: r(17),
    })
}

pub(crate) fn set_core(part: &Partition, vcpu_id: u32, r: &X86CoreRegs) -> Result<(), VmmError> {
    part.set_u64s(
        "set core registers",
        vcpu_id,
        &CORE,
        [
            r.rax,
            r.rbx,
            r.rcx,
            r.rdx,
            r.rsi,
            r.rdi,
            r.rbp,
            r.rsp,
            r.r8,
            r.r9,
            r.r10,
            r.r11,
            r.r12,
            r.r13,
            r.r14,
            r.r15,
            r.rip,
            r.rflags | RFLAGS_ALWAYS_SET,
        ],
    )
}

fn segment_value(seg: X86SegmentReg) -> WHV_REGISTER_VALUE {
    WHV_REGISTER_VALUE {
        Segment: WHV_X64_SEGMENT_REGISTER {
            Base: seg.base,
            Limit: seg.limit,
            Selector: seg.selector,
            Anonymous: WHV_X64_SEGMENT_REGISTER_0 {
                Attributes: seg.attributes,
            },
        },
    }
}

fn table_value(table: X86TableReg) -> WHV_REGISTER_VALUE {
    WHV_REGISTER_VALUE {
        Table: WHV_X64_TABLE_REGISTER {
            Pad: [0; 3],
            Limit: table.limit,
            Base: table.base,
        },
    }
}

pub(crate) fn get_special(part: &Partition, vcpu_id: u32) -> Result<X86SpecialRegs, VmmError> {
    let v = part.get_regs("get special registers", vcpu_id, &SPECIAL)?;
    let r = |i| v.u64_at(i);
    let seg = |i: usize| {
        // SAFETY: element `i` names a segment register, and all its fields are plain integers.
        unsafe {
            let s = v.0[i].Segment;
            X86SegmentReg {
                base: s.Base,
                limit: s.Limit,
                selector: s.Selector,
                attributes: s.Anonymous.Attributes,
            }
        }
    };
    let table = |i: usize| {
        // SAFETY: element `i` names a descriptor table register of plain integers.
        let t = unsafe { v.0[i].Table };
        X86TableReg {
            base: t.Base,
            limit: t.Limit,
        }
    };
    Ok(X86SpecialRegs {
        apic_base: r(0),
        xcr0: part
            .get_regs("get XCR0", vcpu_id, &[WHvX64RegisterXCr0])?
            .u64_at(0),
        efer: r(1),
        cr0: r(2),
        cr2: r(3),
        cr3: r(4),
        cr4: r(5),
        cr8: r(6),
        cs: seg(7),
        ds: seg(8),
        es: seg(9),
        fs: seg(10),
        gs: seg(11),
        ss: seg(12),
        ldtr: seg(13),
        tr: seg(14),
        gdtr: table(15),
        idtr: table(16),
    })
}

pub(crate) fn set_special(
    part: &Partition,
    vcpu_id: u32,
    s: &X86SpecialRegs,
) -> Result<(), VmmError> {
    if s.xcr0 & 1 == 0 {
        return Err(VmmError::InvalidConfig(format!(
            "XCR0 {:#x} must have the x87 bit set",
            s.xcr0
        )));
    }
    let old = part.get_regs("save special registers", vcpu_id, &SPECIAL)?;
    part.set_regs(
        "set special registers",
        vcpu_id,
        &SPECIAL,
        &RegValues([
            reg64(s.apic_base),
            reg64(s.efer),
            reg64(s.cr0),
            reg64(s.cr2),
            reg64(s.cr3),
            reg64(s.cr4),
            reg64(s.cr8),
            segment_value(s.cs),
            segment_value(s.ds),
            segment_value(s.es),
            segment_value(s.fs),
            segment_value(s.gs),
            segment_value(s.ss),
            segment_value(s.ldtr),
            segment_value(s.tr),
            table_value(s.gdtr),
            table_value(s.idtr),
        ]),
    )?;
    if let Err(error) = part.set_u64s("set XCR0", vcpu_id, &[WHvX64RegisterXCr0], [s.xcr0]) {
        part.set_regs("rollback special registers", vcpu_id, &SPECIAL, &old)
            .map_err(|undo| hv_err("set XCR0", format!("{error}, rollback: {undo}")))?;
        return Err(error);
    }
    Ok(())
}

const ACTIVITY: [WHV_REGISTER_NAME; 1] = [WHvRegisterInternalActivityState];

pub(crate) fn get_run_state(part: &Partition, vcpu_id: u32) -> Result<X86VcpuRunState, VmmError> {
    let activity = part
        .get_regs("get activity state", vcpu_id, &ACTIVITY)?
        .u64_at(0);
    Ok(if activity & STARTUP_SUSPEND != 0 {
        X86VcpuRunState::WaitForSipi
    } else if activity & HALT_SUSPEND != 0 {
        X86VcpuRunState::Halted
    } else {
        X86VcpuRunState::Runnable
    })
}

pub(crate) enum ActivityWrite {
    Applied,
    HaltDroppedAfterLapic,
}

/// Writes the activity register. WHP has one startup-suspend bit, so `WaitForInit` parks the vCPU
/// exactly as `WaitForSipi` does.
pub(crate) fn set_run_state(
    part: &Partition,
    vcpu_id: u32,
    state: X86VcpuRunState,
    after_lapic: bool,
) -> Result<ActivityWrite, VmmError> {
    const OP: &str = "set activity state";
    let current = part.get_regs(OP, vcpu_id, &ACTIVITY)?.u64_at(0);
    let target = match state {
        X86VcpuRunState::Runnable => 0,
        X86VcpuRunState::Halted => HALT_SUSPEND,
        X86VcpuRunState::WaitForSipi | X86VcpuRunState::WaitForInit => STARTUP_SUSPEND,
    };
    // An old halt can still read as 2 after a LAPIC write but vanish on the first entry.
    let reassert = after_lapic && target == HALT_SUSPEND;
    if current == target && !reassert {
        return Ok(ActivityWrite::Applied);
    }
    // WHP drops a halt written on top of startup-suspend, so go through the running state.
    if current != 0 {
        part.set_u64s(OP, vcpu_id, &ACTIVITY, [0])?;
    }
    if target != 0 {
        part.set_u64s(OP, vcpu_id, &ACTIVITY, [target])?;
    }
    let now = part.get_regs(OP, vcpu_id, &ACTIVITY)?.u64_at(0);
    if now == target {
        Ok(ActivityWrite::Applied)
    } else if reassert && now == 0 {
        Ok(ActivityWrite::HaltDroppedAfterLapic)
    } else {
        Err(hv_err(
            OP,
            format!("WHP kept {now:#x} instead of {target:#x}"),
        ))
    }
}

/// XSAVE blocks must be 64-byte aligned or `WHvSetVirtualProcessorXsaveState` refuses them.
#[repr(C, align(64))]
#[derive(Clone, Copy)]
struct Block([u8; 64]);

struct AlignedBlob {
    blocks: Vec<Block>,
    len: usize,
}

impl AlignedBlob {
    fn zeroed(len: usize) -> Self {
        Self {
            blocks: vec![Block([0; 64]); len.div_ceil(64)],
            len,
        }
    }

    fn from_slice(src: &[u8]) -> Self {
        let mut blob = Self::zeroed(src.len());
        for (block, chunk) in blob.blocks.iter_mut().zip(src.chunks(64)) {
            block.0[..chunk.len()].copy_from_slice(chunk);
        }
        blob
    }

    fn into_vec(self, len: usize) -> Vec<u8> {
        let mut out: Vec<u8> = self.blocks.iter().flat_map(|b| b.0).collect();
        out.truncate(len.min(self.len));
        out
    }
}

/// Asks WHP for the blob size with an empty buffer, then reads exactly that many bytes.
fn get_blob(
    op: &'static str,
    get: impl Fn(*mut c_void, u32, *mut u32) -> i32,
) -> Result<Vec<u8>, VmmError> {
    let mut needed = 0u32;
    // SAFETY: a zero-length buffer is never written; `needed` is a writable out-pointer.
    let hr = get(null_mut(), 0, &mut needed);
    if hr != HR_INSUFFICIENT_BUFFER {
        hr_err(op, hr)?;
    }
    if needed == 0 {
        return Err(hv_err(op, "WHP reported an empty state blob"));
    }
    let mut blob = AlignedBlob::zeroed(needed as usize);
    let mut written = 0u32;
    // SAFETY: `blob` is writable for at least `needed` bytes.
    hr_err(
        op,
        get(blob.blocks.as_mut_ptr().cast(), needed, &mut written),
    )?;
    if written == 0 || written > needed {
        return Err(hv_err(op, "invalid state byte count"));
    }
    Ok(blob.into_vec(written as usize))
}

fn set_blob(
    op: &'static str,
    set: impl FnOnce(*const c_void, u32) -> i32,
    bytes: &[u8],
) -> Result<(), VmmError> {
    let len = u32::try_from(bytes.len()).map_err(|_| hv_err(op, "state blob exceeds 4 GiB"))?;
    if len == 0 {
        return Err(hv_err(op, "empty state blob"));
    }
    let blob = AlignedBlob::from_slice(bytes);
    // SAFETY: `blob` is 64-byte aligned and readable for `len` bytes.
    hr_err(op, set(blob.blocks.as_ptr().cast(), len))
}

pub(crate) fn get_xsave(part: &Partition, id: u32) -> Result<Vec<u8>, VmmError> {
    if let Some((get, _)) = optional_exports().vp_state {
        return get_blob("WHvGetVirtualProcessorState(XSAVE)", |buf, n, out| {
            // SAFETY: get_blob provides a sized aligned buffer or a zero-size probe.
            unsafe {
                get(
                    part.handle,
                    id,
                    WHvVirtualProcessorStateTypeXsaveState,
                    buf,
                    n,
                    out,
                )
            }
        });
    }
    get_blob("WHvGetVirtualProcessorXsaveState", |buf, n, out| {
        // SAFETY: same aligned buffer contract as the newer API.
        unsafe { WHvGetVirtualProcessorXsaveState(part.handle, id, buf, n, out) }
    })
}

pub(crate) fn set_xsave(part: &Partition, id: u32, blob: &[u8]) -> Result<(), VmmError> {
    if let Some((_, set)) = optional_exports().vp_state {
        return set_blob(
            "WHvSetVirtualProcessorState(XSAVE)",
            |buf, n| {
                // SAFETY: set_blob keeps n aligned bytes live for this call.
                unsafe {
                    set(
                        part.handle,
                        id,
                        WHvVirtualProcessorStateTypeXsaveState,
                        buf,
                        n,
                    )
                }
            },
            blob,
        );
    }
    set_blob(
        "WHvSetVirtualProcessorXsaveState",
        |buf, n| {
            // SAFETY: same aligned buffer contract as the newer API.
            unsafe { WHvSetVirtualProcessorXsaveState(part.handle, id, buf, n) }
        },
        blob,
    )
}

pub(crate) fn get_lapic(part: &Partition, id: u32) -> Result<Vec<u8>, VmmError> {
    get_blob(
        "WHvGetVirtualProcessorInterruptControllerState2",
        |buf, n, out| {
            // SAFETY: get_blob provides a sized aligned buffer or a zero-size probe.
            unsafe { WHvGetVirtualProcessorInterruptControllerState2(part.handle, id, buf, n, out) }
        },
    )
}

pub(crate) fn set_lapic(part: &Partition, id: u32, blob: &[u8]) -> Result<(), VmmError> {
    set_blob(
        "WHvSetVirtualProcessorInterruptControllerState2",
        |buf, n| {
            // SAFETY: set_blob keeps n aligned bytes live for this call.
            unsafe { WHvSetVirtualProcessorInterruptControllerState2(part.handle, id, buf, n) }
        },
        blob,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aligned_blob_keeps_bytes_and_length() {
        let src: Vec<u8> = (0..100).collect();
        let blob = AlignedBlob::from_slice(&src);
        assert!((blob.blocks.as_ptr() as usize).is_multiple_of(64));
        assert_eq!(blob.into_vec(100), src);
        assert_eq!(AlignedBlob::zeroed(100).into_vec(4096).len(), 100);
    }
}
