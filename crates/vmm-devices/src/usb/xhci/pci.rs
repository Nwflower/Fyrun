use super::{Result, fault};
use crate::PciSlot;
use vmm_contracts::PciAddress;
pub const XHCI_BAR0_SIZE: u64 = 0x4000;

#[derive(Clone, Copy, Default)]
pub struct XhciPciConfig {
    pub(in crate::usb) command: u16,
    pub(in crate::usb) bar: u64,
    pub(in crate::usb) line: u8,
    pub(in crate::usb) msix: u16,
    pub(in crate::usb) asserted: bool,
}

impl XhciPciConfig {
    pub const ADDRESS: PciAddress = PciAddress {
        bus: 0,
        device: PciSlot::Xhci as u8,
        function: 0,
    };
    pub fn bar0_gpa(&self) -> u64 {
        self.bar
    }
    pub fn mem_space_enabled(&self) -> bool {
        self.command & 2 != 0
    }
    pub fn bus_master_enabled(&self) -> bool {
        self.command & 4 != 0
    }
    pub fn msix_enabled(&self) -> bool {
        self.msix & 0x8000 != 0
    }
    fn dword(self, reg: u16) -> u32 {
        match reg {
            0 | 0x2c => 0x000d_1b36,
            4 => 0x10_0000 | (u32::from(self.asserted) << 19) | self.command as u32,
            8 => 0x0c03_3001,
            0x10 => self.bar as u32 | 4,
            0x14 => (self.bar >> 32) as u32,
            0x34 => 0x90,
            0x3c => 0x100 | self.line as u32,
            0x60 => 0x30,
            0x90 => 0x000f_a011 | (self.msix as u32) << 16,
            0x94 => 0x3000,
            0x98 => 0x3800,
            0xa0 => 0x0002_0010,
            0xac => 0x11,
            0xb0 => 0x0011_0000,
            _ => 0,
        }
    }
    fn mask(offset: u16, size: u8) -> Result<u32> {
        if offset >= 4096 || !matches!(size, 1 | 2 | 4) || !offset.is_multiple_of(size as u16) {
            return Err(fault("invalid config access"));
        }
        Ok(u32::MAX >> (32 - size * 8))
    }
    pub fn config_read(self, offset: u16, size: u8) -> Result<u32> {
        Ok((self.dword(offset & !3) >> ((offset & 3) * 8)) & Self::mask(offset, size)?)
    }
    pub(in crate::usb) fn write(&mut self, offset: u16, size: u8, value: u32) -> Result<()> {
        let mask = Self::mask(offset, size)?;
        let shift = (offset & 3) * 8;
        let reg = offset & !3;
        let merged = (self.dword(reg) & !(mask << shift)) | ((value & mask) << shift);
        match reg {
            4 => self.command = merged as u16 & 0x406,
            0x10 => self.bar = (self.bar & !0xffff_ffff) | u64::from(merged & !0x3fff),
            0x14 => self.bar = (self.bar & 0xffff_ffff) | ((merged as u64) << 32),
            0x3c => self.line = merged as u8,
            0x90 => self.msix = (merged >> 16) as u16 & 0xc000,
            _ => {}
        }
        Ok(())
    }
}
