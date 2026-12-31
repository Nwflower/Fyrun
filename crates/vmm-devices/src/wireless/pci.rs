use super::{Result, fault};
use crate::PciSlot;
use vmm_contracts::{IrqSink, MsiMessage, PciAddress};

pub const BAR_SIZE: u64 = 0x2000;
#[derive(Clone, Copy)]
pub struct WlanPciConfig {
    pub(super) command: u16,
    pub(super) bar: u32,
    pub(super) msix: u16,
    pub(super) table: [u32; 4],
    // Track ownership separately so stopping one side cannot cancel the other's IRQ.
    pub(super) pending: u8,
}
impl Default for WlanPciConfig {
    fn default() -> Self {
        Self {
            command: 0,
            bar: 0,
            msix: 0,
            table: [0, 0, 0, 1],
            pending: 0,
        }
    }
}
impl WlanPciConfig {
    pub const ADDRESS: PciAddress = PciAddress {
        bus: 0,
        device: PciSlot::ReimsWlan as u8,
        function: 0,
    };
    pub fn bar0_gpa(self) -> u64 {
        self.bar.into()
    }
    pub fn mem_space_enabled(self) -> bool {
        self.command & 2 != 0
    }
    pub fn bus_master_enabled(self) -> bool {
        self.command & 4 != 0
    }
    pub fn msix_enabled(self) -> bool {
        self.msix & 0x8000 != 0
    }
    fn word(self, reg: u16) -> u32 {
        match reg {
            0 => 0x5248_1234,
            4 => 0x0010_0000 | self.command as u32,
            8 => 0x0280_0001,
            0x10 => self.bar,
            0x2c => 0x1100_1af4,
            0x34 => 0x40,
            0x40 => 0x11 | ((self.msix as u32) << 16),
            0x44 => 0x1000,
            0x48 => 0x1800,
            _ => 0,
        }
    }
    fn mask(offset: u16, size: u8) -> Result<u32> {
        if offset >= 4096 || !matches!(size, 1 | 2 | 4) || !offset.is_multiple_of(size.into()) {
            return Err(fault("PCI access"));
        }
        Ok(u32::MAX >> (32 - size * 8))
    }
    pub fn config_read(self, offset: u16, size: u8) -> Result<u32> {
        Ok((self.word(offset & !3) >> ((offset & 3) * 8)) & Self::mask(offset, size)?)
    }
    pub(super) fn write(&mut self, offset: u16, size: u8, value: u32) -> Result<()> {
        let mask = Self::mask(offset, size)?;
        let shift = (offset & 3) * 8;
        let reg = offset & !3;
        let v = (self.word(reg) & !(mask << shift)) | ((value & mask) << shift);
        match reg {
            4 => self.command = v as u16 & 0x406,
            0x10 => self.bar = v & !0x1fff,
            0x40 => self.msix = (v >> 16) as u16 & 0xc000,
            _ => {}
        }
        Ok(())
    }
    pub(super) fn deliver(&mut self, irq: &dyn IrqSink) -> Result<()> {
        if self.pending != 0 && self.msix == 0x8000 && self.table[3] == 0 {
            irq.signal_msi(MsiMessage {
                address: (u64::from(self.table[1]) << 32) | u64::from(self.table[0]),
                data: self.table[2],
            })?;
            self.pending = 0;
        }
        Ok(())
    }
}
