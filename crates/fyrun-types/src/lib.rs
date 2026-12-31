//! Cross-crate contracts for FyRun (Layer 0, OS-agnostic).
//!
//! All platform-specific types (`windows-sys`, Linux KVM ioctls) are strictly forbidden here
//! (enforced mechanically by `tools/checks/check_dependencies.py`).

pub mod arm64;
pub mod backend;
pub mod device;
pub mod graphics;
pub mod guest_mem_ops;
pub mod guest_memory;
pub mod hypervisor;
pub mod memory;
pub mod plugin;
pub mod storage;
pub mod vmstate;

use serde::{Deserialize, Serialize};
use std::fmt;

pub use arm64::{
    Arm64ExecConfig, Arm64ExecRoute, GicV3InterruptSink, GicV3IrqKind, PauthPolicy, TcrGranule,
    VmapplePlatformConfig,
};
pub use device::{
    BusAccessResult, IoPortHandler, IrqSink, MmioHandler, PciAddress, PciBarKind, PciBarSpec,
};
pub use graphics::{DisplayMode, ReimsGpuBarLayout, ReimsGpuConfig, SharedPoolSlice};
pub use guest_memory::{GuestMemory, PinnedGuestSlice};
pub use hypervisor::{
    CpuidEntry, CpuidExit, DoorbellMatch, DoorbellToken, ExitCompletion, GsiRoute, GsiTarget,
    HypervisorCaps, IoAccess, IoDirection, IrqFdToken, MmioAccess, MsiMessage, MsrEntry, MsrExit,
    NotifierHandle, VcpuExitHandler, VcpuExitReason, VcpuRunControl, VmConfig, X86CoreRegs,
    X86PendingEvent, X86SegmentReg, X86SpecialRegs, X86TableReg, X86VcpuRunState,
};
pub use memory::{
    AddressRange, AddressRangeKind, AddressSpacePlan, HostMapping, HostRegionKind, HostRegionSlice,
    MappingToken, MemoryLayout, MemoryProt,
};
pub use plugin::{
    CpuAffinityPolicy, HostSimdCap, MAX_PLUGIN_VMSTATE_BYTES, MAX_TUNING_PROFILE_BYTES,
    PluginStateSectionMeta, RDBP_ABI_MAJOR, RDBP_ABI_MINOR, RDBP_DESCRIPTOR_BYTES, RdbpDescriptor,
    RdbpDeviceKind, RdbpHandshake, TuningProfile, VsockAddr, VsockBackend, VsockOp, VsockPacket,
    rdbp_features,
};
pub use storage::{
    AsyncBlockBackend, AudioBackend, AudioDirection, AudioFormat, BlockBackend, BlockCaps,
    BlockCompletion, BlockOp, BlockRequest, BlockRequestId, BlockSegment, DiskFormat,
};
pub use vmstate::{VMSTATE_MAGIC, VMSTATE_SCHEMA_V1, VmStateCodec, VmStateHeader, VmStateSection};

/// Semantic version of the cross-crate contract surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContractVersion {
    /// Bootstrap contract established prior to Phase 0 empirical profiling.
    V0_1,
    /// Initial Phase 0 freeze (superseded by V1_1 before Phase 1 dispatch).
    V1_0,
    /// W0 / Phase 1.0 contract (superseded by V1_2 after cross-family Critic audit).
    V1_1,
    /// Cross-family hardened contract: full x86 vCPU state (`X86SpecialRegs`, MSRs, XSAVE/LAPIC,
    /// run/pending state), exception/IRQ injection & backend-owned RIP completion, CPUID/GSI/irqfd,
    /// `unsafe` raw-pointer boundaries, scatter-gather block I/O, BAR5 GPU layout, and `PinnedGuestSlice`.
    V1_2,
    /// Additive Phase 6 contract: zero-code `TuningProfile`, `RDBP v1` 64-byte wire descriptor &
    /// handshake, `PluginStateSectionMeta`, and OS-agnostic `VsockBackend` (backward-compatible
    /// with `V1_2` VMState snapshots).
    V1_3,
}

impl ContractVersion {
    pub const CURRENT: Self = Self::V1_3;
}

/// Target guest CPU architecture.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GuestArch {
    X86_64,
    Arm64,
}

/// Guest physical address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Gpa(pub u64);

impl Gpa {
    pub const fn checked_add(self, offset: u64) -> Option<Self> {
        match self.0.checked_add(offset) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }
}

/// Unified structured error across all VMM layers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VmmError {
    InvalidConfig(String),
    HypervisorUnavailable(String),
    HypervisorOp { op: &'static str, detail: String },
    MemoryMap(String),
    Device(String),
    Storage(String),
    VmState(String),
    Unsupported(&'static str),
}

impl fmt::Display for VmmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(msg) => write!(f, "invalid config: {msg}"),
            Self::HypervisorUnavailable(msg) => write!(f, "hypervisor unavailable: {msg}"),
            Self::HypervisorOp { op, detail } => write!(f, "hypervisor {op} failed: {detail}"),
            Self::MemoryMap(msg) => write!(f, "memory map error: {msg}"),
            Self::Device(msg) => write!(f, "device error: {msg}"),
            Self::Storage(msg) => write!(f, "storage error: {msg}"),
            Self::VmState(msg) => write!(f, "vmstate error: {msg}"),
            Self::Unsupported(feat) => write!(f, "unsupported feature: {feat}"),
        }
    }
}

impl std::error::Error for VmmError {}

/// Marks an explicitly tracked, unverified stub only permitted inside OPEN DAG tasks.
/// `tools/checks/check_stubs.py` blocks this macro outside allowlisted open tasks.
#[macro_export]
macro_rules! vmm_unverified_stub {
    ($tag:literal) => {
        Err($crate::VmmError::Unsupported($tag))
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_layouts_and_vmapple_plan_are_valid() {
        assert!(MemoryLayout::macos_q35().validate().is_ok());
        assert!(MemoryLayout::linux_default().validate().is_ok());
        let vm = MemoryLayout::vmapple_arm64();
        assert_eq!(vm.pcie_ecam_base, 0x4000_0000);
        assert_eq!(vm.pci_mmio32_base, 0x5000_0000);
        assert_eq!(vm.pci_mmio32_size, 0xB000_0000);
        assert_eq!(vm.high_ram_base, 0x1_0000_0000);
        assert!(vm.validate().is_ok());
        assert!(
            AddressSpacePlan::vmapple_arm64(8 * MemoryLayout::GIB)
                .validate()
                .is_ok()
        );
        assert_eq!(ContractVersion::CURRENT, ContractVersion::V1_3);
    }

    #[test]
    fn overlapping_or_unaligned_layout_is_rejected() {
        let mut bad = MemoryLayout::macos_q35();
        bad.low_ram_limit = bad.pci_mmio32_base + 4096;
        assert!(bad.validate().is_err());

        let mut unaligned = MemoryLayout::macos_q35();
        unaligned.pci_mmio32_base += 1;
        assert!(unaligned.validate().is_err());
    }
}
