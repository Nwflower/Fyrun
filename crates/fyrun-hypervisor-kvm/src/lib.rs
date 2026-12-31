//! Linux x86-64 KVM backend.

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod cancel;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub mod caps;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod cpuid;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod exits;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod ffi;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod ioctl;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod irq;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod memory;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod msrs;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod probe;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod regs;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod vcpu;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod vm;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use irq::ioapic_route;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use probe::{ProbeExit, ProbeReport, probe};
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use vcpu::{KvmCanceller, KvmVcpu};
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use vm::{KvmFactory, KvmVm};

pub use fyrun_hypervisor::{
    HypervisorFactory, HypervisorVcpu, HypervisorVm, VcpuCanceller, VcpuHandle,
};
use fyrun_types::{HypervisorCaps, VmmError};

/// Reports whether the current compile target supports the Linux KVM backend.
pub const fn is_supported_target() -> bool {
    cfg!(all(target_os = "linux", target_arch = "x86_64"))
}

/// Validates target availability before opening `/dev/kvm`.
pub fn ensure_target_supported() -> Result<(), VmmError> {
    if is_supported_target() {
        Ok(())
    } else {
        Err(VmmError::HypervisorUnavailable(
            "KVM backend requires Linux x86_64".into(),
        ))
    }
}

/// Static split-irqchip profile for configuration defaults. Use the host probe for real limits.
pub const fn baseline_kvm_caps() -> HypervisorCaps {
    HypervisorCaps {
        local_apic_emulation: true,
        x2apic_emulation: true,
        dirty_page_tracking: true,
        async_gpa_prefault: false,
        map_gpa_range2: false,
        reset_partition: false,
        tsc_deadline_supported: true,
        doorbell_unique_match_only: false,
        split_irqchip: true,
        max_vcpus: 254,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_probe_matches_cfg() {
        assert_eq!(is_supported_target(), ensure_target_supported().is_ok());
        assert!(baseline_kvm_caps().split_irqchip);
    }
}
