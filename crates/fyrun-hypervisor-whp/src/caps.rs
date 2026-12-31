//! Live WHP capability probing: features, optional Win11 exports, the Win10 doorbell
//! table quirk, and `WHvX64RegisterTscDeadline` acceptance across CPU vendors.

use std::ffi::{CStr, c_void};
use std::mem::transmute;
use std::sync::OnceLock;

use fyrun_types::{HypervisorCaps, VmmError};
use windows_sys::Win32::System::Hypervisor::*;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress, LoadLibraryA};

use crate::ffi::{Partition, RegValues, capability, hr_err};

const FEATURE_LOCAL_APIC: u64 = 1 << 1;
const FEATURE_DIRTY_PAGE_TRACKING: u64 = 1 << 3;

/// Supported partition size. Win10 19045 accepts up to 240 vCPUs, but `WHvSetupPartition` takes
/// 0.2 s at 64 and seconds at 240, so the limit is declared rather than probed.
const MAX_VCPUS: u32 = 64;

type RawExport = unsafe extern "system" fn() -> isize;
type AdviseGpaRangeFn = unsafe extern "system" fn(
    WHV_PARTITION_HANDLE,
    *const WHV_MEMORY_RANGE_ENTRY,
    u32,
    WHV_ADVISE_GPA_RANGE_CODE,
    *const c_void,
    u32,
) -> i32;
type ResetPartitionFn = unsafe extern "system" fn(WHV_PARTITION_HANDLE) -> i32;

type GetVpState = unsafe extern "system" fn(
    WHV_PARTITION_HANDLE,
    u32,
    WHV_VIRTUAL_PROCESSOR_STATE_TYPE,
    *mut c_void,
    u32,
    *mut u32,
) -> i32;
type SetVpState = unsafe extern "system" fn(
    WHV_PARTITION_HANDLE,
    u32,
    WHV_VIRTUAL_PROCESSOR_STATE_TYPE,
    *const c_void,
    u32,
) -> i32;
pub(crate) type TimeFn = unsafe extern "system" fn(WHV_PARTITION_HANDLE) -> i32;

/// Resolve optional exports at run time so older hosts can load the backend.
#[derive(Clone, Copy)]
pub(crate) struct OptionalExports {
    pub(crate) advise_gpa_range: Option<AdviseGpaRangeFn>,
    pub(crate) reset_partition: Option<ResetPartitionFn>,
    pub(crate) vp_state: Option<(GetVpState, SetVpState)>,
    pub(crate) time: Option<(TimeFn, TimeFn)>,
    map_gpa_range2: bool,
    create_notification_port: bool,
}

pub(crate) fn optional_exports() -> &'static OptionalExports {
    static EXPORTS: OnceLock<OptionalExports> = OnceLock::new();
    EXPORTS.get_or_init(resolve_exports)
}

fn resolve_exports() -> OptionalExports {
    let dll = c"WinHvPlatform.dll";
    // SAFETY: `dll` is a NUL-terminated static string for both loader calls.
    let module = unsafe {
        let loaded = GetModuleHandleA(dll.as_ptr().cast());
        if loaded.is_null() {
            LoadLibraryA(dll.as_ptr().cast())
        } else {
            loaded
        }
    };
    let find = |symbol: &CStr| -> Option<RawExport> {
        if module.is_null() {
            None
        } else {
            // SAFETY: `module` is a loaded DLL that is never freed, and `symbol` is NUL-terminated.
            unsafe { GetProcAddress(module, symbol.as_ptr().cast()) }
        }
    };
    let advise = find(c"WHvAdviseGpaRange");
    let reset = find(c"WHvResetPartition");
    OptionalExports {
        // SAFETY: the export has exactly the documented `WHvAdviseGpaRange` signature.
        advise_gpa_range: advise.map(|f| unsafe { transmute::<RawExport, AdviseGpaRangeFn>(f) }),
        // SAFETY: the export has exactly the documented `WHvResetPartition` signature.
        reset_partition: reset.map(|f| unsafe { transmute::<RawExport, ResetPartitionFn>(f) }),
        vp_state: find(c"WHvGetVirtualProcessorState")
            .zip(find(c"WHvSetVirtualProcessorState"))
            .map(|(get, set)| {
                // SAFETY: the paired exports have the SDK VP state signatures.
                unsafe {
                    (
                        transmute::<RawExport, GetVpState>(get),
                        transmute::<RawExport, SetVpState>(set),
                    )
                }
            }),
        time: find(c"WHvSuspendPartitionTime")
            .zip(find(c"WHvResumePartitionTime"))
            .map(|(suspend, resume)| {
                // SAFETY: both exports accept only a partition handle and return HRESULT.
                unsafe {
                    (
                        transmute::<RawExport, TimeFn>(suspend),
                        transmute::<RawExport, TimeFn>(resume),
                    )
                }
            }),
        map_gpa_range2: find(c"WHvMapGpaRange2").is_some(),
        create_notification_port: find(c"WHvCreateNotificationPort").is_some(),
    }
}

struct ScratchProbe {
    x2apic: bool,
    tsc_deadline: bool,
}

/// Builds a throwaway one-vCPU partition (about 1 ms) and asks it what no capability code answers.
///
/// It is never the guest's own partition: Win10 19045 refuses to re-create a deleted vCPU index
/// (`E_INVALIDARG`). It maps no guest memory, because Win10 19045 lets only one partition per
/// process hold GPA mappings.
fn scratch_probe(local_apic: bool) -> Result<ScratchProbe, VmmError> {
    let part = Partition::create()?;
    part.set_property(
        "WHvSetPartitionProperty(probe ProcessorCount)",
        WHvPartitionPropertyCodeProcessorCount,
        1u32,
    )?;
    let x2apic = local_apic
        && part.try_set_property(
            WHvPartitionPropertyCodeLocalApicEmulationMode,
            &[WHvX64LocalApicEmulationModeX2Apic],
        ) >= 0;
    if local_apic && !x2apic {
        part.set_property(
            "WHvSetPartitionProperty(probe LocalApicEmulationMode)",
            WHvPartitionPropertyCodeLocalApicEmulationMode,
            WHvX64LocalApicEmulationModeXApic,
        )?;
    }
    hr_err("WHvSetupPartition(probe)", part.setup())?;
    // SAFETY: the partition is set up and index 0 is below its processor count; dropping `part`
    // also deletes this vCPU.
    hr_err("WHvCreateVirtualProcessor(probe)", unsafe {
        WHvCreateVirtualProcessor(part.handle, 0, 0)
    })?;
    let name = [WHvX64RegisterTscDeadline];
    let mut value = RegValues::from_u64s([0]);
    let tsc_deadline =
        part.try_set_regs(0, &name, &value) >= 0 && part.try_get_regs(0, &name, &mut value) >= 0;
    Ok(ScratchProbe {
        x2apic,
        tsc_deadline,
    })
}

/// Probes the live host. Every call builds and tears down a scratch partition.
pub fn probe_host_caps() -> Result<HypervisorCaps, VmmError> {
    let present = capability(
        "WHvGetCapability(HypervisorPresent)",
        WHvCapabilityCodeHypervisorPresent,
    )?;
    // SAFETY: `HypervisorPresent` is the union field this capability code fills.
    if unsafe { present.HypervisorPresent } == 0 {
        return Err(VmmError::HypervisorUnavailable(
            "Windows Hypervisor Platform is not enabled".into(),
        ));
    }
    let features = capability("WHvGetCapability(Features)", WHvCapabilityCodeFeatures)?;
    // SAFETY: `Features` is the union field this capability code fills.
    let features = unsafe { features.Features.AsUINT64 };
    let local_apic_emulation = features & FEATURE_LOCAL_APIC != 0;
    let probe = scratch_probe(local_apic_emulation)?;
    let exports = optional_exports();
    Ok(HypervisorCaps {
        local_apic_emulation,
        x2apic_emulation: probe.x2apic,
        dirty_page_tracking: features & FEATURE_DIRTY_PAGE_TRACKING != 0,
        async_gpa_prefault: exports.advise_gpa_range.is_some(),
        map_gpa_range2: exports.map_gpa_range2,
        reset_partition: exports.reset_partition.is_some(),
        tsc_deadline_supported: probe.tsc_deadline,
        doorbell_unique_match_only: !exports.create_notification_port,
        split_irqchip: false,
        max_vcpus: MAX_VCPUS,
    })
}

/// The perfmon capability arrived with build 20348. Older implementations
/// can still support a subset of the extended APIC exit traps.
pub(crate) fn legacy_startup_trap() -> u64 {
    if capability(
        "WHP perfmon probe",
        WHvCapabilityCodeProcessorPerfmonFeatures,
    )
    .is_ok()
    {
        return 0;
    }
    match capability("WHP exit probe", WHvCapabilityCodeExtendedVmExits) {
        // SAFETY: this capability fills the ExtendedVmExits union member.
        Ok(value) => unsafe { value.ExtendedVmExits.AsUINT64 },
        Err(_) => 0,
    }
}

/// Returns the capabilities of this host, probing it once per process.
pub(crate) fn host_caps() -> Result<HypervisorCaps, VmmError> {
    static CAPS: OnceLock<HypervisorCaps> = OnceLock::new();
    if let Some(caps) = CAPS.get() {
        return Ok(*caps);
    }
    let caps = probe_host_caps()?;
    Ok(*CAPS.get_or_init(|| caps))
}
