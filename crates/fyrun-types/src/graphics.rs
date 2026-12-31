//! Native `reims-graphics-pci` (PCI `1234:5247`) transport contracts (`contracts-v1.2`).
//!
//! Mirrors the frozen wire/BAR contract in `reims-vgpu/crates/reims-vgpu-c/include/reims_vgpu.h`
//! and E001 Windows RTX 4070 Ti empirical requirements.

use serde::{Deserialize, Serialize};

use crate::{Gpa, GuestArch, VmmError};

/// Hardware BAR indices, sizes, and offsets matching `reims_vgpu.h:117-184`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReimsGpuBarLayout;

impl ReimsGpuBarLayout {
    pub const PCI_VENDOR_ID: u16 = 0x1234;
    pub const PCI_DEVICE_ID: u16 = 0x5247;
    pub const PCI_CLASS: u16 = 0x0380;
    pub const PCI_BAR_REGISTERS: u8 = 0;
    pub const PCI_BAR_REGION: u8 = 2;
    pub const PCI_BAR_DOORBELLS: u8 = 4;
    pub const PCI_BAR_SCANOUTS: u8 = 5;
    pub const BAR0_REGISTERS_SIZE: u64 = 4096;
    pub const BAR0_MSIX_OFFSET: u64 = 2048;
    pub const BAR0_MSIX_VECTORS: u16 = 1;
    pub const BAR0_REG_DOORBELL: u64 = 32;
    pub const DOORBELL_CONTROL_VALUE: u32 = 0;
    pub const DOORBELL_REGISTER_PAGE: u32 = u32::MAX;
    pub const BAR2_REGION_SIZE: u64 = 1024 * 1024 * 1024;
    pub const BAR2_ALLOCATIONS_OFFSET: u64 = 4 * 1024 * 1024;
    pub const BAR4_DOORBELLS_SIZE: u64 = 4 * 1024 * 1024;
    pub const BAR4_DOORBELL_PAGE_SIZE: u64 = 16 * 1024;
    pub const BAR4_DOORBELL_PAGES: u32 = 256;
    pub const MAX_DOORBELL_ROUTES: u32 = 128;
    pub const MAX_DISPLAYS: u32 = 4;
}

/// Display resolution and refresh configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayMode {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
}

/// One dynamically mapped block inside the guest's Shared Pool (2 MiB GPA alignment per `reims_vgpu.h`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedPoolSlice {
    pub gpa: Gpa,
    pub length: u64,
}

impl SharedPoolSlice {
    pub const GPA_ALIGN: u64 = 2 * 1024 * 1024;
    pub const LEN_ALIGN: u64 = 64 * 1024;

    pub fn validate(&self) -> Result<(), VmmError> {
        if !self.gpa.0.is_multiple_of(Self::GPA_ALIGN) {
            return Err(VmmError::MemoryMap(format!(
                "shared pool gpa {:#x} is not 2 MiB aligned",
                self.gpa.0
            )));
        }
        if self.length == 0 || !self.length.is_multiple_of(Self::LEN_ALIGN) {
            return Err(VmmError::MemoryMap(format!(
                "shared pool length {:#x} must be non-zero 64 KiB aligned",
                self.length
            )));
        }
        self.gpa
            .0
            .checked_add(self.length)
            .ok_or_else(|| VmmError::MemoryMap("shared pool slice GPA overflow".into()))?;
        Ok(())
    }
}

/// Top-level device configuration for `fyrun-gpu-reims`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReimsGpuConfig {
    pub guest_arch: GuestArch,
    pub displays: Vec<DisplayMode>,
    pub pool_base: Gpa,
    pub pool_size: u64,
    pub enable_dirty_scanout_watch: bool,
    /// Enabled on Linux KVM (`ioeventfd`) and gated on Windows per E001/P001 (`WHvCreateNotificationPort`).
    pub enable_route_doorbell: bool,
}

impl ReimsGpuConfig {
    pub fn validate(&self) -> Result<(), VmmError> {
        if self.displays.is_empty()
            || self.displays.len() > (ReimsGpuBarLayout::MAX_DISPLAYS as usize)
        {
            return Err(VmmError::InvalidConfig(format!(
                "display count {} outside 1..={}",
                self.displays.len(),
                ReimsGpuBarLayout::MAX_DISPLAYS
            )));
        }
        if self.pool_size > 0 {
            if !self.pool_base.0.is_multiple_of(SharedPoolSlice::GPA_ALIGN) {
                return Err(VmmError::InvalidConfig(format!(
                    "pool_base {:#x} must be 2 MiB aligned",
                    self.pool_base.0
                )));
            }
            if !self.pool_size.is_multiple_of(SharedPoolSlice::GPA_ALIGN) {
                return Err(VmmError::InvalidConfig(format!(
                    "pool_size {:#x} must be a 2 MiB multiple",
                    self.pool_size
                )));
            }
            self.pool_base
                .0
                .checked_add(self.pool_size)
                .ok_or_else(|| VmmError::InvalidConfig("shared pool GPA range overflow".into()))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_pool_and_config_alignment_enforced() {
        let ok = SharedPoolSlice {
            gpa: Gpa(0x000a_c000_0000),
            length: 16 * 1024 * 1024,
        };
        assert!(ok.validate().is_ok());

        let bad = SharedPoolSlice {
            gpa: Gpa(0x000a_c000_1000),
            length: 16 * 1024 * 1024,
        };
        assert!(bad.validate().is_err());

        let bad_cfg = ReimsGpuConfig {
            guest_arch: GuestArch::X86_64,
            displays: vec![DisplayMode {
                width: 1920,
                height: 1080,
                refresh_hz: 60,
            }],
            pool_base: Gpa(0x000a_c000_0000),
            pool_size: 1024 * 1024,
            enable_dirty_scanout_watch: true,
            enable_route_doorbell: false,
        };
        assert!(bad_cfg.validate().is_err());
    }
}
