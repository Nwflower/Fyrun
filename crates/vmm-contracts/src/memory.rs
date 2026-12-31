//! Architecture-neutral guest physical memory layouts and host mapping descriptors (Layer 0).

use serde::{Deserialize, Serialize};

use crate::VmmError;

/// Category of an address window in a machine's [`AddressSpacePlan`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AddressRangeKind {
    Ram,
    PciMmio32,
    PciMmio64,
    PcieEcam,
    Firmware,
    SharedPool,
    Reserved,
}

/// Named guest physical address window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddressRange {
    pub kind: AddressRangeKind,
    pub start: u64,
    pub size: u64,
}

impl AddressRange {
    pub fn end(self) -> Result<u64, VmmError> {
        self.start
            .checked_add(self.size)
            .ok_or_else(|| VmmError::InvalidConfig(format!("range overflow at {:#x}", self.start)))
    }
}

/// Architecture-neutral, non-overlapping set of guest physical windows.
///
/// Replaces fixed-order assumptions (such as `MMIO < ECAM`) so both x86-64 Q35 and ARM64
/// `vmapple` (`ECAM=0x4000_0000`, `MMIO=0x5000_0000`, `RAM=0x1_0000_0000`) validate cleanly.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddressSpacePlan {
    pub ranges: Vec<AddressRange>,
}

impl AddressSpacePlan {
    pub fn validate(&self) -> Result<(), VmmError> {
        let mut spans: Vec<(u64, u64)> = Vec::with_capacity(self.ranges.len());
        for range in &self.ranges {
            if range.size == 0 {
                return Err(VmmError::InvalidConfig(format!(
                    "zero-sized range {:?} at {:#x}",
                    range.kind, range.start
                )));
            }
            spans.push((range.start, range.end()?));
        }
        spans.sort_by_key(|&(start, _)| start);
        for pair in spans.windows(2) {
            if pair[0].1 > pair[1].0 {
                return Err(VmmError::InvalidConfig(format!(
                    "overlapping address ranges [{:#x}..{:#x}) and [{:#x}..{:#x})",
                    pair[0].0, pair[0].1, pair[1].0, pair[1].1
                )));
            }
        }
        Ok(())
    }

    /// Frozen `vmapple` ARM64 guest layout aligned with `vendor/qemu/hw/vmapple/vmapple.c:115-139`.
    pub fn vmapple_arm64(ram_size: u64) -> Self {
        Self {
            ranges: vec![
                AddressRange {
                    kind: AddressRangeKind::PcieEcam,
                    start: 0x4000_0000,
                    size: 0x1000_0000, // 256 MiB
                },
                AddressRange {
                    kind: AddressRangeKind::PciMmio32,
                    start: 0x5000_0000,
                    size: 0xB000_0000, // 2,816 MiB (fits 1 GiB BAR2)
                },
                AddressRange {
                    kind: AddressRangeKind::Ram,
                    start: 0x1_0000_0000,
                    size: ram_size,
                },
            ],
        }
    }
}

/// Configurable guest physical memory layout.
///
/// macOS x86-64 with `reims-graphics-pci` requires `low_ram_limit = 1 GiB` so the 1 GiB BAR2
/// fits below 4 GiB alongside PCIe ECAM, IOAPIC, LAPIC, and OVMF flash (P004).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryLayout {
    pub low_ram_limit: u64,
    pub pci_mmio32_base: u64,
    pub pci_mmio32_size: u64,
    pub pcie_ecam_base: u64,
    pub pcie_ecam_size: u64,
    pub high_ram_base: u64,
}

impl MemoryLayout {
    pub const GIB: u64 = 1024 * 1024 * 1024;
    pub const MIB: u64 = 1024 * 1024;
    pub const PAGE_SIZE: u64 = 4096;

    /// Default layout for x86-64 macOS guests with `reims-graphics-pci` (1 GiB BAR2 below 4 GiB).
    pub const fn macos_q35() -> Self {
        Self {
            low_ram_limit: Self::GIB,
            pci_mmio32_base: 0x4000_0000,
            pci_mmio32_size: 0xA000_0000,
            pcie_ecam_base: 0xE000_0000,
            pcie_ecam_size: 256 * Self::MIB,
            high_ram_base: 0x1_0000_0000,
        }
    }

    /// Standard layout for x86-64 Linux/Android guests without a 1 GiB 32-bit GPU BAR.
    pub const fn linux_default() -> Self {
        Self {
            low_ram_limit: 3 * Self::GIB,
            pci_mmio32_base: 0xC000_0000,
            pci_mmio32_size: 256 * Self::MIB,
            pcie_ecam_base: 0xE000_0000,
            pcie_ecam_size: 256 * Self::MIB,
            high_ram_base: 0x1_0000_0000,
        }
    }

    /// Standard layout for ARM64 `vmapple` guests (`vmapple.c:115-139`: ECAM `0x4000_0000`,
    /// PCI MMIO `0x5000_0000` (2,816 MiB), RAM `0x1_0000_0000`).
    pub const fn vmapple_arm64() -> Self {
        Self {
            low_ram_limit: 0,
            pci_mmio32_base: 0x5000_0000,
            pci_mmio32_size: 0xB000_0000,
            pcie_ecam_base: 0x4000_0000,
            pcie_ecam_size: 256 * Self::MIB,
            high_ram_base: 0x1_0000_0000,
        }
    }

    /// Converts this layout into an [`AddressSpacePlan`] for general non-overlap validation.
    pub fn to_plan(&self) -> AddressSpacePlan {
        let mut ranges = Vec::with_capacity(3);
        if self.low_ram_limit > 0 {
            ranges.push(AddressRange {
                kind: AddressRangeKind::Ram,
                start: 0,
                size: self.low_ram_limit,
            });
        }
        ranges.push(AddressRange {
            kind: AddressRangeKind::PciMmio32,
            start: self.pci_mmio32_base,
            size: self.pci_mmio32_size,
        });
        ranges.push(AddressRange {
            kind: AddressRangeKind::PcieEcam,
            start: self.pcie_ecam_base,
            size: self.pcie_ecam_size,
        });
        AddressSpacePlan { ranges }
    }

    /// Validates page alignment, non-overlap, and `high_ram_base` ordering.
    pub fn validate(&self) -> Result<(), VmmError> {
        for (name, val) in [
            ("low_ram_limit", self.low_ram_limit),
            ("pci_mmio32_base", self.pci_mmio32_base),
            ("pci_mmio32_size", self.pci_mmio32_size),
            ("pcie_ecam_base", self.pcie_ecam_base),
            ("pcie_ecam_size", self.pcie_ecam_size),
            ("high_ram_base", self.high_ram_base),
        ] {
            if !val.is_multiple_of(Self::PAGE_SIZE) {
                return Err(VmmError::InvalidConfig(format!(
                    "{name} ({val:#x}) must be 4 KiB aligned"
                )));
            }
        }
        let plan = self.to_plan();
        plan.validate()?;
        for r in &plan.ranges {
            if r.end()? > self.high_ram_base {
                return Err(VmmError::InvalidConfig(format!(
                    "{:?} range exceeds high_ram_base {:#x}",
                    r.kind, self.high_ram_base
                )));
            }
        }
        Ok(())
    }
}

/// Memory protection flags for guest physical mappings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryProt {
    pub read: bool,
    pub write: bool,
    pub execute: bool,
}

impl MemoryProt {
    pub const RWX: Self = Self {
        read: true,
        write: true,
        execute: true,
    };
    pub const RX: Self = Self {
        read: true,
        write: false,
        execute: true,
    };
    pub const RW: Self = Self {
        read: true,
        write: true,
        execute: false,
    };
    pub const RO: Self = Self {
        read: true,
        write: false,
        execute: false,
    };
}

/// Descriptor for an OS-backed shareable memory region (Windows Section or Linux `memfd`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostRegionKind {
    WindowsSection { raw_handle: usize },
    LinuxMemfd { raw_fd: i32 },
    Anonymous,
}

/// Sub-range inside an OS-backed host memory region used for zero-copy GPU/DMA sharing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostRegionSlice {
    pub kind: HostRegionKind,
    pub byte_offset: u64,
    pub byte_len: u64,
}

/// Complete host virtual-memory mapping descriptor handed to `unsafe fn HypervisorVm::map_region`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostMapping {
    pub host_ptr: usize,
    pub byte_len: u64,
    pub backing: HostRegionKind,
    pub backing_offset: u64,
    pub prot: MemoryProt,
    /// Requests hardware dirty-page tracking at map time (required by WHP).
    pub track_dirty: bool,
}

/// Opaque handle identifying a live GPA mapping for explicit unmap and dirty-bitmap queries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MappingToken(pub u64);
