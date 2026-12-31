//! Windows x86_64 WHP capability, dynamic export, TSC-deadline, and single-slot doorbell probes.

use std::ffi::{CStr, c_char, c_void};
use std::mem::size_of;
use std::ptr::{null, null_mut};

use vmm_contracts::VmmError;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::Hypervisor::*;

use super::whp_bench::{
    DoorbellProbe, TscDeadlineProbe, WhpCapabilitiesReport, WhpOptionalExports,
    decode_feature_bits, format_hr,
};
use super::whp_win::{BenchPartition, check_hr};

const GPA_DOORBELL_TEST: u64 = 0x2000_0000;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryA(lp_lib_file_name: *const c_char) -> *mut c_void;
    fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const c_char) -> *mut c_void;
    fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
    fn CreateEventW(
        lp_event_attributes: *const c_void,
        b_manual_reset: i32,
        b_initial_state: i32,
        lp_name: *const u16,
    ) -> HANDLE;
}

fn probe_exports() -> WhpOptionalExports {
    // SAFETY: `c"WinHvPlatform.dll"` is a valid NUL-terminated C string; module is freed below.
    let module = unsafe { LoadLibraryA(c"WinHvPlatform.dll".as_ptr()) };
    if module.is_null() {
        return WhpOptionalExports::default();
    }
    let has = |sym: &CStr| -> bool {
        // SAFETY: `module` is a live HMODULE and `sym` is a valid NUL-terminated CStr.
        !unsafe { GetProcAddress(module, sym.as_ptr()) }.is_null()
    };
    let out = WhpOptionalExports {
        advise_gpa_range: has(c"WHvAdviseGpaRange"),
        map_gpa_range2: has(c"WHvMapGpaRange2"),
        reset_partition: has(c"WHvResetPartition"),
        register_partition_doorbell_event: has(c"WHvRegisterPartitionDoorbellEvent"),
        unregister_partition_doorbell_event: has(c"WHvUnregisterPartitionDoorbellEvent"),
        create_notification_port: has(c"WHvCreateNotificationPort"),
    };
    // SAFETY: `module` was returned by `LoadLibraryA` and is released once.
    unsafe {
        let _ = FreeLibrary(module);
    }
    out
}

fn get_cap<T: Default>(code: WHV_CAPABILITY_CODE, op: &'static str) -> Result<T, VmmError> {
    let (mut val, mut written) = (T::default(), 0u32);
    // SAFETY: `val` matches the requested WHP capability code's native type.
    check_hr(op, unsafe {
        WHvGetCapability(
            code,
            (&raw mut val).cast(),
            size_of::<T>() as u32,
            &mut written,
        )
    })?;
    Ok(val)
}

pub(super) fn probe_capabilities() -> Result<WhpCapabilitiesReport, VmmError> {
    if get_cap::<i32>(WHvCapabilityCodeHypervisorPresent, "HypervisorPresent")? == 0 {
        return Err(VmmError::HypervisorUnavailable(
            "HypervisorPresent=0".into(),
        ));
    }
    let features_raw = get_cap::<u64>(WHvCapabilityCodeFeatures, "Features")?;
    let ext_raw = get_cap::<u64>(WHvCapabilityCodeExtendedVmExits, "ExtendedVmExits")?;
    let (mut perfmon, mut written) = ([0u8; 64], 0u32);
    // SAFETY: buffer is oversized for `WHV_PROCESSOR_PERFMON_FEATURES` probe.
    let perfmon_hr = unsafe {
        WHvGetCapability(
            WHvCapabilityCodeProcessorPerfmonFeatures,
            perfmon.as_mut_ptr().cast(),
            perfmon.len() as u32,
            &mut written,
        )
    };
    let (partial_unmap, local_apic, xsave, dirty, spec_ctrl, apic_rr, idle_susp) =
        decode_feature_bits(features_raw);
    Ok(WhpCapabilitiesReport {
        hypervisor_present: true,
        features_raw,
        partial_unmap,
        local_apic_emulation: local_apic,
        xsave,
        dirty_page_tracking: dirty,
        speculation_control: spec_ctrl,
        apic_remote_read: apic_rr,
        idle_suspend: idle_susp,
        extended_vm_exits_raw: ext_raw,
        cpuid_exit_supported: ext_raw & (1 << 0) != 0,
        msr_exit_supported: ext_raw & (1 << 1) != 0,
        exception_exit_supported: ext_raw & (1 << 2) != 0,
        perfmon_hr,
        perfmon_hr_hex: format_hr(perfmon_hr),
        exports: probe_exports(),
    })
}

pub(super) fn probe_tsc_deadline() -> Result<TscDeadlineProbe, VmmError> {
    let mut part = BenchPartition::create()?;
    let mut mode_label = "X2Apic";
    let x2 = WHvX64LocalApicEmulationModeX2Apic as u32;
    if part
        .set_prop(WHvPartitionPropertyCodeLocalApicEmulationMode, &x2)
        .is_err()
    {
        mode_label = "XApic";
        let x1 = WHvX64LocalApicEmulationModeXApic as u32;
        part.set_prop(WHvPartitionPropertyCodeLocalApicEmulationMode, &x1)?;
    }
    part.setup_and_map(&[0xf4])?;
    let (name, val) = (WHvX64RegisterTscDeadline, WHV_REGISTER_VALUE { Reg64: 0 });
    // SAFETY: valid vCPU 0, 1 register entry.
    let set_hr = unsafe { WHvSetVirtualProcessorRegisters(part.handle(), 0, &name, 1, &val) };
    let mut out_val = WHV_REGISTER_VALUE::default();
    // SAFETY: valid vCPU 0, 1 writable output register entry.
    let get_hr =
        unsafe { WHvGetVirtualProcessorRegisters(part.handle(), 0, &name, 1, &mut out_val) };
    Ok(TscDeadlineProbe {
        lapic_mode: mode_label.to_owned(),
        set_hr,
        set_hr_hex: format_hr(set_hr),
        get_hr,
        get_hr_hex: format_hr(get_hr),
        refused: set_hr < 0 || get_hr < 0,
    })
}

pub(super) fn probe_doorbell(exports: &WhpOptionalExports) -> Result<DoorbellProbe, VmmError> {
    let bug = exports.has_win10_doorbell_unique_match_bug();
    let (register_hr, unregister_hr) = if exports.register_partition_doorbell_event
        && exports.unregister_partition_doorbell_event
    {
        let mut part = BenchPartition::create()?;
        part.setup_and_map(&[0xf4])?;
        // SAFETY: creates an unnamed auto-reset Win32 event; closed before returning.
        let event: HANDLE = unsafe { CreateEventW(null(), 0, 0, null_mut()) };
        if event.is_null() {
            return Err(VmmError::Device("CreateEventW returned null".into()));
        }
        // Single descriptor only: never register a duplicate match tuple in-process (P001).
        let match_data = WHV_DOORBELL_MATCH_DATA {
            GuestAddress: GPA_DOORBELL_TEST,
            Value: 0,
            Length: 4,
            _bitfield: 0b11, // MatchOnValue | MatchOnLength
        };
        // SAFETY: partition handle, match_data pointer, and event handle are all valid.
        let reg = unsafe { WHvRegisterPartitionDoorbellEvent(part.handle(), &match_data, event) };
        let unreg = if reg >= 0 {
            // SAFETY: unregistering the exact single descriptor registered immediately above.
            unsafe { WHvUnregisterPartitionDoorbellEvent(part.handle(), &match_data) }
        } else {
            reg
        };
        // SAFETY: `event` was created by `CreateEventW` and is closed once.
        unsafe {
            let _ = CloseHandle(event);
        }
        (reg, unreg)
    } else {
        (-1, -1)
    };
    Ok(DoorbellProbe {
        unique_match_bug_detected: bug,
        register_hr,
        register_hr_hex: format_hr(register_hr),
        unregister_hr,
        unregister_hr_hex: format_hr(unregister_hr),
        single_slot_ok: register_hr >= 0 && unregister_hr >= 0,
    })
}
