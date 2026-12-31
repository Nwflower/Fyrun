//! ARM64 -> x86-64 execution options, PAuth policy, GICv3, and `vmapple` contracts (`contracts-v1.1`).
//!
//! Route selection is an empirical Layer 4/evidence choice (see `E002` + `E003`), not a Layer 0
//! hard-coded constant; guest translation granule (`TCR_EL1.TG0`/`TG1`) is tracked dynamically.

use serde::{Deserialize, Serialize};

use crate::{Gpa, VmmError};

/// Candidate ARM64 -> x86-64 execution architectures.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Arm64ExecRoute {
    /// Clean-room Rust host-mode tiered JIT with set-associative SoftTLB and direct Rust device calls.
    RouteBHostModeTieredJit,
    /// Hardware-MMU guest-mode tiered JIT inside x86-64 WHP/KVM.
    RouteAHardwareMmuGuestJit,
}

/// Architectural AArch64 Stage-1 translation granule (`TCR_EL1.TG0` / `TG1`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TcrGranule {
    Granule4K,
    Granule16K,
    Granule64K,
}

impl TcrGranule {
    pub const fn bytes(self) -> u32 {
        match self {
            Self::Granule4K => 4096,
            Self::Granule16K => 16_384,
            Self::Granule64K => 65_536,
        }
    }
}

/// Pointer Authentication execution semantics (strictly separated in benchmarks and VMState).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PauthPolicy {
    /// Full architectural QARMA5 signing and verification.
    FullQarma5,
    /// Full architectural QARMA3 signing and verification.
    FullQarma3,
    /// Fast implementation-defined non-cryptographic hash (matches QEMU `-cpu max` default).
    ImpdefFast,
    /// No-op compatibility mode matching `pauth-null=on` (pointer unchanged; XPAC clears bits).
    NullCompat,
}

/// Execution configuration for `vmm-arm64-exec`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Arm64ExecConfig {
    pub route: Arm64ExecRoute,
    pub pauth_policy: PauthPolicy,
    /// Initial SoftTLB indexing optimization hint; actual guest page size follows live `TCR_EL1`.
    pub softtlb_granule_hint: TcrGranule,
    pub jit_code_cache_mib: u32,
    pub tlb_entries_per_vcpu: u32,
    /// Opt-in host virtual-memory guard arena (disabled by default until E003 proves need).
    pub host_vm_arena_enabled: bool,
}

impl Arm64ExecConfig {
    /// Default working configuration for Apple Silicon macOS guests (subject to E003 re-validation).
    pub const fn macos_default() -> Self {
        Self {
            route: Arm64ExecRoute::RouteBHostModeTieredJit,
            pauth_policy: PauthPolicy::NullCompat,
            softtlb_granule_hint: TcrGranule::Granule16K,
            jit_code_cache_mib: 256,
            tlb_entries_per_vcpu: 4096,
            host_vm_arena_enabled: false,
        }
    }

    pub fn validate(&self) -> Result<(), VmmError> {
        if self.tlb_entries_per_vcpu == 0 || !self.tlb_entries_per_vcpu.is_power_of_two() {
            return Err(VmmError::InvalidConfig(format!(
                "tlb_entries_per_vcpu {} must be a non-zero power of two",
                self.tlb_entries_per_vcpu
            )));
        }
        if self.jit_code_cache_mib < 16 {
            return Err(VmmError::InvalidConfig(
                "jit_code_cache_mib must be >= 16 MiB".into(),
            ));
        }
        Ok(())
    }
}

/// GICv3 interrupt class.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GicV3IrqKind {
    Sgi,
    Ppi,
    Spi,
    Lpi,
}

/// OS-agnostic GICv3 interrupt injection contract for `vmm-arm64-exec`.
pub trait GicV3InterruptSink: Send + Sync {
    fn set_irq(
        &self,
        kind: GicV3IrqKind,
        intid: u32,
        target_vcpu: Option<u32>,
        high: bool,
    ) -> Result<(), VmmError>;
}

/// Platform memory map and identity parameters for `vmapple` ARM64 macOS guests.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmapplePlatformConfig {
    pub ram_base: Gpa,
    pub ram_size: u64,
    pub pool_room_base: Gpa,
    pub pool_room_size: u64,
    pub serial_number: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_arm64_default_uses_16k_hint_and_validates() {
        let cfg = Arm64ExecConfig::macos_default();
        assert_eq!(cfg.route, Arm64ExecRoute::RouteBHostModeTieredJit);
        assert_eq!(cfg.softtlb_granule_hint.bytes(), 16_384);
        assert!(cfg.validate().is_ok());
    }
}
