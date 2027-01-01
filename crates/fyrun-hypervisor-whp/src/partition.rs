//! Partition configuration and the `HypervisorVm`/`HypervisorFactory` implementations.

use std::sync::{Arc, Mutex};

use fyrun_hypervisor::{HypervisorFactory, HypervisorVm, VcpuHandle};
use fyrun_types::{
    DoorbellMatch, DoorbellToken, Gpa, GsiRoute, GuestArch, HostMapping, HypervisorCaps,
    IrqFdToken, MappingToken, MsiMessage, NotifierHandle, VmConfig, VmmError,
};
use windows_sys::Win32::System::Hypervisor::*;

use crate::caps::{host_caps, optional_exports};
use crate::cpuid::{CpuidPolicy, EXTRA_LEAVES};
use crate::doorbell::Doorbells;
use crate::ffi::{
    HR_HV_FEATURE_UNAVAILABLE, HR_HV_INVALID_PARAMETER, HR_UNKNOWN_PROPERTY, Partition, hr_err,
    hv_err, report_teardown,
};
use crate::interrupt::request_msi;
use crate::memory::GuestMap;
use crate::vcpu::{VmShared, WhpVcpu};
use windows_sys::Win32::Foundation::{
    E_INVALIDARG, WHV_E_INVALID_PARTITION_CONFIG, WHV_E_UNSUPPORTED_HYPERVISOR_CONFIG,
    WHV_E_UNSUPPORTED_PROCESSOR_CONFIG,
};

const EXIT_CPUID: u64 = 1 << 0;
const EXIT_MSR: u64 = 1 << 1;
const EXIT_EXCEPTION: u64 = 1 << 2;
const EXIT_APIC_INIT_SIPI: u64 = 1 << 6;
const MSR_EXIT_UNHANDLED: u64 = 1 << 0;
const EXCEPTION_GENERAL_PROTECTION: u64 = 1 << 13;

/// Creates WHP partitions.
#[derive(Clone, Copy, Debug, Default)]
pub struct WhpFactory;

impl HypervisorFactory for WhpFactory {
    fn create_vm(&self, config: VmConfig) -> Result<Arc<dyn HypervisorVm>, VmmError> {
        Ok(Arc::new(WhpVm::create(config)?))
    }
}

/// One WHP partition with its mappings, doorbells, and GSI routes.
///
/// Dropping it unregisters every doorbell and unmaps all guest memory, even while vCPU handles
/// still keep the partition itself alive.
pub struct WhpVm {
    pub(crate) shared: Arc<VmShared>,
    doorbells: Doorbells,
    gsi_routes: Mutex<Vec<GsiRoute>>,
    caps: HypervisorCaps,
    vcpu_count: u32,
    x2apic: bool,
    sysenter_intercepts: bool,
}

#[derive(Clone, Copy)]
struct PartitionFeatures {
    msr_action_list: bool,
    legacy_startup_trap: bool,
}

fn configure(
    part: &Partition,
    config: &VmConfig,
    x2apic: bool,
    caps: &HypervisorCaps,
    features: PartitionFeatures,
) -> Result<bool, VmmError> {
    part.set_property(
        "WHvSetPartitionProperty(ProcessorCount)",
        WHvPartitionPropertyCodeProcessorCount,
        u32::from(config.vcpu_count),
    )?;
    if caps.local_apic_emulation {
        part.set_property(
            "WHvSetPartitionProperty(LocalApicEmulationMode)",
            WHvPartitionPropertyCodeLocalApicEmulationMode,
            if x2apic {
                WHvX64LocalApicEmulationModeX2Apic
            } else {
                WHvX64LocalApicEmulationModeXApic
            },
        )?;
    }
    let mut exits = EXIT_CPUID | EXIT_MSR;
    // On pre-Server 2022 WHP a halted firmware AP can miss a second INIT.
    // Use only the xAPIC trap here: x2APIC has a different destination field.
    if features.legacy_startup_trap
        && config.vcpu_count > 1
        && caps.local_apic_emulation
        && !x2apic
        && crate::caps::legacy_startup_trap() & EXIT_APIC_INIT_SIPI != 0
    {
        exits |= EXIT_APIC_INIT_SIPI;
    }
    if config.intercept_msr_gp {
        exits |= EXIT_EXCEPTION;
    }
    part.set_property(
        "WHvSetPartitionProperty(ExtendedVmExits)",
        WHvPartitionPropertyCodeExtendedVmExits,
        exits,
    )?;
    if config.intercept_msr_gp {
        part.set_property(
            "WHvSetPartitionProperty(ExceptionExitBitmap)",
            WHvPartitionPropertyCodeExceptionExitBitmap,
            EXCEPTION_GENERAL_PROTECTION,
        )?;
    }
    let mut sysenter_intercepts = false;
    // On newer builds trap both directions, including RDMSR that would
    // otherwise complete in the hypervisor with just the low 32 bits.
    if config.intercept_msr_gp && features.msr_action_list {
        let pointers = [0x175, 0x176].map(|index| WHV_MSR_ACTION_ENTRY {
            Index: index,
            ReadAction: WHvMsrActionExit as u8,
            WriteAction: WHvMsrActionExit as u8,
            Reserved: 0,
        });
        let hr = part.try_set_property(WHvPartitionPropertyCodeMsrActionList, &pointers);
        if !matches!(
            hr,
            HR_UNKNOWN_PROPERTY
                | E_INVALIDARG
                | HR_HV_INVALID_PARAMETER
                | HR_HV_FEATURE_UNAVAILABLE
        ) {
            hr_err("WHvSetPartitionProperty(MsrActionList)", hr)?;
            sysenter_intercepts = true;
        }
    }
    // Windows before 1903 lacks this property and always exits on unhandled MSRs.
    let hr = part.try_set_property(
        WHvPartitionPropertyCodeX64MsrExitBitmap,
        &[MSR_EXIT_UNHANDLED],
    );
    if !matches!(hr, HR_UNKNOWN_PROPERTY | HR_HV_FEATURE_UNAVAILABLE) {
        hr_err("WHvSetPartitionProperty(X64MsrExitBitmap)", hr)?;
    }
    Ok(sysenter_intercepts)
}

enum SetupError {
    Rejected(VmmError),
    Other(VmmError),
}
impl From<VmmError> for SetupError {
    fn from(error: VmmError) -> Self {
        Self::Other(error)
    }
}

fn setup_status(op: &'static str, hr: i32) -> Result<(), SetupError> {
    hr_err(op, hr).map_err(|e| match hr {
        E_INVALIDARG
        | HR_HV_INVALID_PARAMETER
        | HR_HV_FEATURE_UNAVAILABLE
        | HR_UNKNOWN_PROPERTY
        | WHV_E_INVALID_PARTITION_CONFIG
        | WHV_E_UNSUPPORTED_PROCESSOR_CONFIG
        | WHV_E_UNSUPPORTED_HYPERVISOR_CONFIG => SetupError::Rejected(e),
        _ => SetupError::Other(e),
    })
}

fn compatible_partition_with_features<T>(
    initial: PartitionFeatures,
    build: impl Fn(PartitionFeatures, &[u32]) -> Result<T, SetupError>,
) -> Result<T, VmmError> {
    let mut attempts = vec![initial];
    if initial.msr_action_list {
        attempts.push(PartitionFeatures {
            msr_action_list: false,
            ..initial
        });
    }
    if initial.legacy_startup_trap {
        attempts.push(PartitionFeatures {
            msr_action_list: false,
            legacy_startup_trap: false,
        });
    }
    let mut last_err = None;
    for (idx, features) in attempts.into_iter().enumerate() {
        match compatible_partition(|extra| build(features, extra)) {
            Ok(part) => {
                if idx > 0 {
                    eprintln!(
                        "[fyrun-hypervisor-whp] WHvSetupPartition succeeded after fallback (msr_action_list={}, legacy_startup_trap={})",
                        features.msr_action_list, features.legacy_startup_trap
                    );
                }
                return Ok(part);
            }
            Err(e) => {
                eprintln!(
                    "[fyrun-hypervisor-whp] partition setup failed (msr_action_list={}, legacy_startup_trap={}): {e}",
                    features.msr_action_list, features.legacy_startup_trap
                );
                last_err = Some(e);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| hv_err("WHvSetupPartition", "no partition attempts")))
}

fn compatible_partition<T>(build: impl Fn(&[u32]) -> Result<T, SetupError>) -> Result<T, VmmError> {
    use SetupError::{Other, Rejected};
    match build(&EXTRA_LEAVES) {
        Err(Rejected(_)) => {}
        Err(Other(e)) => return Err(e),
        Ok(part) => return Ok(part),
    }
    // Always rebuild from a fresh partition. Explicit policy entries are
    // present even in the baseline and cannot be silently discarded.
    let mut part = build(&[]).map_err(|e| match e {
        Rejected(e) | Other(e) => e,
    })?;
    let mut accepted = Vec::new();
    for leaf in EXTRA_LEAVES {
        accepted.push(leaf);
        match build(&accepted) {
            Ok(next) => part = next,
            Err(Rejected(e)) => {
                accepted.pop();
                eprintln!("[fyrun-hypervisor-whp] CPUID leaf {leaf:#x} unavailable: {e}");
            }
            Err(Other(e)) => return Err(e),
        }
    }
    Ok(part)
}

struct TimeGuard<'a> {
    part: &'a Partition,
    resume: Option<crate::caps::TimeFn>,
}
impl TimeGuard<'_> {
    fn finish(&mut self) -> i32 {
        if let Some(resume) = self.resume.take() {
            // SAFETY: this guard owns a successful suspend on a live partition.
            unsafe { resume(self.part.handle) }
        } else {
            0
        }
    }
}
impl Drop for TimeGuard<'_> {
    fn drop(&mut self) {
        report_teardown("WHvResumePartitionTime", self.finish());
    }
}

impl WhpVm {
    /// Bracket a stopped-VM snapshot or restore across all CPUs. The callback
    /// receives false on hosts without the pair, where time continues to run.
    pub fn with_suspended_time<T>(
        &mut self,
        transfer: impl FnOnce(bool) -> Result<T, VmmError>,
    ) -> Result<T, VmmError> {
        let Some((suspend, resume)) = optional_exports().time else {
            return transfer(false);
        };
        let part = &self.shared.part;
        // SAFETY: the partition is live and its owner serializes stopped transfers.
        hr_err("WHvSuspendPartitionTime", unsafe { suspend(part.handle) })?;
        let mut guard = TimeGuard {
            part,
            resume: Some(resume),
        };
        let result = transfer(true);
        let resumed = hr_err("WHvResumePartitionTime", guard.finish());
        match (result, resumed) {
            (Err(cause), Err(undo)) => Err(hv_err(
                "partition time",
                format!("{cause}, resume failed: {undo}"),
            )),
            (_, Err(e)) => Err(e),
            (r, Ok(())) => r,
        }
    }

    pub fn create(config: VmConfig) -> Result<Self, VmmError> {
        if config.arch != GuestArch::X86_64 {
            return Err(VmmError::InvalidConfig(format!(
                "WHP on x86_64 cannot run a {:?} guest",
                config.arch
            )));
        }
        let caps = host_caps()?;
        let vcpu_count = u32::from(config.vcpu_count);
        if vcpu_count == 0 || vcpu_count > caps.max_vcpus {
            return Err(VmmError::InvalidConfig(format!(
                "vcpu_count {vcpu_count} is outside 1..={}",
                caps.max_vcpus
            )));
        }
        let x2apic = config.enable_x2apic && caps.local_apic_emulation && caps.x2apic_emulation;

        let cpuid = CpuidPolicy::new(
            config.cpuid_policy.clone(),
            x2apic,
            caps.tsc_deadline_supported,
        );
        let initial = PartitionFeatures {
            msr_action_list: config.intercept_msr_gp,
            legacy_startup_trap: config.vcpu_count > 1
                && caps.local_apic_emulation
                && !x2apic
                && crate::caps::legacy_startup_trap() & EXIT_APIC_INIT_SIPI != 0,
        };
        let (part, sysenter_intercepts) =
            compatible_partition_with_features(initial, |features, extra| {
                let part = Arc::new(Partition::create()?);
                let intercept = configure(&part, &config, x2apic, &caps, features)?;
                setup_status(
                    "WHvSetPartitionProperty(CpuidExitList)",
                    part.try_set_property(
                        WHvPartitionPropertyCodeCpuidExitList,
                        &cpuid.exit_leaves(extra),
                    ),
                )?;
                setup_status("WHvSetupPartition", part.setup())?;
                Ok((part, intercept))
            })?;
        Ok(Self {
            doorbells: Doorbells::new(Arc::clone(&part), caps.doorbell_unique_match_only),
            shared: Arc::new(VmShared {
                map: GuestMap::new(Arc::clone(&part), caps.dirty_page_tracking),
                part,
                cpuid,
                local_apic: caps.local_apic_emulation,
                vcpu_count,
            }),
            gsi_routes: Mutex::new(Vec::new()),
            caps,
            vcpu_count,
            x2apic,
            sysenter_intercepts,
        })
    }

    /// True when WHP accepted forced SYSENTER ESP/EIP read and write exits.
    /// Otherwise a native RDMSR bypasses the backend's full-width shadow.
    pub fn sysenter_intercepts(&self) -> bool {
        self.sysenter_intercepts
    }

    /// Returns the routes last installed with `set_gsi_routes`.
    pub fn gsi_routes(&self) -> Result<Vec<GsiRoute>, VmmError> {
        self.gsi_routes
            .lock()
            .map(|routes| routes.clone())
            .map_err(|_| VmmError::Device("GSI route lock poisoned".into()))
    }
}

impl Drop for WhpVm {
    fn drop(&mut self) {
        self.doorbells.unregister_all();
        self.shared.map.unmap_all();
    }
}

impl HypervisorVm for WhpVm {
    fn caps(&self) -> HypervisorCaps {
        self.caps
    }

    fn create_vcpu(&self, vcpu_id: u32) -> Result<VcpuHandle, VmmError> {
        if vcpu_id >= self.vcpu_count {
            return Err(VmmError::InvalidConfig(format!(
                "vCPU {vcpu_id} is outside the configured {}",
                self.vcpu_count
            )));
        }
        let (vcpu, canceller) = WhpVcpu::create(Arc::clone(&self.shared), vcpu_id)?;
        Ok(VcpuHandle {
            vcpu: Box::new(vcpu),
            canceller: Arc::new(canceller),
        })
    }

    unsafe fn map_region(&self, gpa: Gpa, mapping: HostMapping) -> Result<MappingToken, VmmError> {
        // SAFETY: forwarded from this method's own contract.
        unsafe { self.shared.map.map(gpa, mapping) }
    }

    fn unmap_region(&self, token: MappingToken) -> Result<(), VmmError> {
        self.shared.map.unmap(token)
    }

    fn signal_msi(&self, msg: MsiMessage) -> Result<(), VmmError> {
        if !self.caps.local_apic_emulation {
            return Err(VmmError::Unsupported("MSI without WHP local APIC"));
        }
        request_msi(&self.shared.part, msg, self.x2apic)
    }

    /// Records the routes for the machine's own IOAPIC and MSI lookup. WHP has no in-kernel
    /// routing, so interrupts are raised with `signal_msi`.
    fn set_gsi_routes(&self, routes: &[GsiRoute]) -> Result<(), VmmError> {
        *self
            .gsi_routes
            .lock()
            .map_err(|_| VmmError::Device("GSI route lock poisoned".into()))? = routes.to_vec();
        Ok(())
    }

    fn register_irqfd(
        &self,
        _gsi: u32,
        _notifier: NotifierHandle,
    ) -> Result<Option<IrqFdToken>, VmmError> {
        Ok(None)
    }

    fn unregister_irqfd(&self, token: IrqFdToken) -> Result<(), VmmError> {
        Err(VmmError::Device(format!(
            "unknown irqfd token {} (WHP registers none)",
            token.0
        )))
    }

    fn register_doorbell(
        &self,
        match_desc: DoorbellMatch,
        notifier: NotifierHandle,
    ) -> Result<Option<DoorbellToken>, VmmError> {
        self.doorbells.register(match_desc, notifier)
    }

    fn unregister_doorbell(&self, token: DoorbellToken) -> Result<(), VmmError> {
        self.doorbells.unregister(token)
    }

    fn query_dirty_bitmap(
        &self,
        token: MappingToken,
        offset: u64,
        byte_len: u64,
        bitmap: &mut [u64],
    ) -> Result<(), VmmError> {
        self.shared.map.query_dirty(token, offset, byte_len, bitmap)
    }

    fn prefault_region(
        &self,
        token: MappingToken,
        offset: u64,
        byte_len: u64,
    ) -> Result<(), VmmError> {
        self.shared.map.prefault(token, offset, byte_len)
    }

    fn reset(&self) -> Result<(), VmmError> {
        let Some(reset) = optional_exports().reset_partition else {
            return Err(VmmError::Unsupported("WHvResetPartition"));
        };
        // SAFETY: the export matches its documented signature and the partition is live.
        hr_err("WHvResetPartition", unsafe {
            reset(self.shared.part.handle)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejected_cpuid_leaf_preserves_remaining_intercepts() {
        let accepted = compatible_partition(|leaves| {
            if leaves.contains(&0x1a) {
                Err(SetupError::Rejected(hv_err(
                    "WHvSetupPartition",
                    "HRESULT=0x80070057",
                )))
            } else {
                Ok(leaves.to_vec())
            }
        })
        .unwrap();
        assert_eq!(accepted, [4, 0xd, 0x1f, 0x4000_0010, 0x8000_0021]);
    }

    #[test]
    fn setup_retries_without_msr_action_list_on_feature_unavailable() {
        let initial = PartitionFeatures {
            msr_action_list: true,
            legacy_startup_trap: false,
        };
        let used = compatible_partition_with_features(initial, |features, _| {
            if features.msr_action_list {
                setup_status("WHvSetupPartition", HR_HV_FEATURE_UNAVAILABLE)?;
            }
            Ok(features.msr_action_list)
        })
        .unwrap();
        assert!(!used);
    }
}
