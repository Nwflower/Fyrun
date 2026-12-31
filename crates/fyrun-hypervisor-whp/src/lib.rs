//! Windows Hypervisor Platform (WHP) backend.
//!
//! [`WhpFactory`] builds a [`WhpVm`] whose vCPUs run without any global lock: every vCPU owns its
//! `WHvEmulator`, its exit loop, and its sticky cancel flag.

#[cfg(all(windows, target_arch = "x86_64"))]
pub mod caps;
#[cfg(all(windows, target_arch = "x86_64"))]
mod probe;
#[cfg(all(windows, target_arch = "x86_64"))]
pub use probe::{ProbeExit, ProbeReport, probe};
#[cfg(all(windows, target_arch = "x86_64"))]
mod cpuid;
#[cfg(all(windows, target_arch = "x86_64"))]
mod doorbell;
#[cfg(all(windows, target_arch = "x86_64"))]
mod emulation;
#[cfg(all(windows, target_arch = "x86_64"))]
mod exits;
#[cfg(all(windows, target_arch = "x86_64"))]
mod ffi;
#[cfg(all(windows, target_arch = "x86_64"))]
mod interrupt;
#[cfg(all(windows, target_arch = "x86_64"))]
mod memory;
#[cfg(all(windows, target_arch = "x86_64"))]
mod msrs;
#[cfg(all(windows, target_arch = "x86_64"))]
mod partition;
#[cfg(all(windows, target_arch = "x86_64"))]
mod regs;
#[cfg(all(windows, target_arch = "x86_64"))]
mod string_io;
#[cfg(all(windows, target_arch = "x86_64"))]
mod vcpu;
#[cfg(all(windows, target_arch = "x86_64"))]
mod window;

#[cfg(all(windows, target_arch = "x86_64"))]
pub use partition::{WhpFactory, WhpVm};
#[cfg(all(windows, target_arch = "x86_64"))]
pub use vcpu::{WhpCanceller, WhpVcpu};

pub use fyrun_hypervisor::{
    HypervisorFactory, HypervisorVcpu, HypervisorVm, VcpuCanceller, VcpuHandle,
};
use fyrun_types::VmmError;

/// Reports whether the current compile target supports the Windows WHP backend.
pub const fn is_supported_target() -> bool {
    cfg!(all(windows, target_arch = "x86_64"))
}

/// Validates target availability before creating a WHP partition.
pub fn ensure_target_supported() -> Result<(), VmmError> {
    if is_supported_target() {
        Ok(())
    } else {
        Err(VmmError::HypervisorUnavailable(
            "WHP backend requires Windows x86_64".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_probe_matches_cfg() {
        assert_eq!(is_supported_target(), ensure_target_supported().is_ok());
    }
}
