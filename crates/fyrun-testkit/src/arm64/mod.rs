//! ARM64 correctness differential oracle, Tier A kernels and the E008 hardware probe.
//!
//! Benchmarking, Alpine staging, quiet-window orchestration, and A/B/B/A attribution live
//! exclusively in `tools/bench/`.

mod command;
#[cfg(feature = "arm64-fixtures")]
pub mod fixtures;
pub mod hw_mmu_probe;
pub mod mmu_payloads;
pub mod payloads;

pub use payloads::{
    ARM64_IMAGE_MAGIC, Arm64WorkloadKind, BuiltPayload, PSCI_SYSTEM_OFF, PayloadScale,
    VIRT_PL011_UART_BASE, VIRT_RAM_BASE, build_all_payloads, build_payload,
};

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
mod isa_expected;
#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
pub mod isa_probes;
#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
pub mod real_os;
#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
pub mod tier2_diff;
#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
mod tier2_images;
#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
mod tier2_live;
#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
mod tier2_smp;

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
pub use tier2_diff::{Tier2Workload, check_tier2_parity, check_tier2_qemu_parity};
#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
pub use tier2_smp::{SmpWorkload, check_smp_parity};
