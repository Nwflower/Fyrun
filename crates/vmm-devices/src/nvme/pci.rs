//! Type 0 PCIe endpoint. The machine owns BAR routing and the INTA# to GSI mapping.

use super::{MAX_IO_QUEUES, msix};

pub const NVME_BAR0_SIZE: u64 = 16 * 1024;
pub(super) const VID: u16 = 0x1b36;
const ID: u32 = 0x0010_0000 | VID as u32;
const MSE: u16 = 1 << 1;
const BME: u16 = 1 << 2;
const INTX_DISABLE: u16 = 1 << 10;

#[derive(Clone, Copy, Debug, Default)]
pub struct NvmePciConfig {
    control: u16,
    command: u16,
    bar: u64,
    line: u8,
    pub(super) interrupt_pending: bool,
}

impl NvmePciConfig {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn bar0_gpa(&self) -> u64 {
        self.bar
    }

    pub fn mem_space_enabled(&self) -> bool {
        self.command & MSE != 0
    }

    pub fn bus_master_enabled(&self) -> bool {
        self.command & BME != 0
    }

    pub fn intx_disabled(&self) -> bool {
        self.command & INTX_DISABLE != 0
    }

    pub fn msix_enabled(&self) -> bool {
        self.control & 0x8000 != 0
    }

    pub(super) fn function_mask(&self) -> bool {
        self.control & 0x4000 != 0
    }

    fn dword(&self, offset: u16) -> u32 {
        match offset {
            0x00 | 0x2c => ID,
            0x04 => (1 << 20) | (u32::from(self.interrupt_pending) << 19) | u32::from(self.command),
            0x08 => 0x0108_0201,
            0x10 => self.bar as u32 | 4,
            0x14 => (self.bar >> 32) as u32,
            0x34 => 0x40,
            0x3c => 0x100 | u32::from(self.line),
            0x40 => 0x0002_8010, // PCIe capability v2, endpoint, next MSI-X.
            0x4c => 0x11,        // Gen1 x1 link capabilities
            0x50 => 0x0011_0000, // negotiated speed and width
            0x80 => (u32::from(self.control | MAX_IO_QUEUES) << 16) | 0x11,
            0x84 => msix::TABLE as u32,
            0x88 => msix::PBA as u32,
            _ => 0,
        }
    }

    fn mask(offset: u16, size: u8) -> Option<u32> {
        if offset >= 4096 || !matches!(size, 1 | 2 | 4) || !offset.is_multiple_of(size.into()) {
            return None;
        }
        Some(u32::MAX >> (32 - size * 8))
    }

    pub fn config_read(&self, offset: u16, size: u8) -> u32 {
        match Self::mask(offset, size) {
            Some(mask) => (self.dword(offset & !3) >> (8 * (offset & 3))) & mask,
            None => u32::MAX,
        }
    }

    pub fn config_write(&mut self, offset: u16, size: u8, value: u32) {
        let Some(mask) = Self::mask(offset, size) else {
            return;
        };
        let base = offset & !3;
        let shift = 8 * (offset & 3);
        let merged = (self.dword(base) & !(mask << shift)) | ((value & mask) << shift);
        match base {
            0x04 => self.command = merged as u16 & (MSE | BME | INTX_DISABLE),
            // Hardwired address bits also implement all-ones sizing probes.
            0x10 => {
                self.bar = (self.bar & !0xffff_ffff) | (u64::from(merged) & !(NVME_BAR0_SIZE - 1))
            }
            0x14 => self.bar = (self.bar & 0xffff_ffff) | (u64::from(merged) << 32),
            0x3c => self.line = merged as u8,
            0x80 => self.control = (merged >> 16) as u16 & 0xc000,
            _ => {}
        }
    }
}
