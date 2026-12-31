//! Board-specific address windows. Public constants in platform retain LinuxVirt semantics.
use super::*;
use vmm_contracts::MemoryLayout;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Arm64MachineProfile {
    #[default]
    LinuxVirt,
    Vmapple,
}

#[derive(Clone, Copy, Debug)]
pub struct Arm64AddressMap {
    pub gicd: u64,
    pub gicd_size: u64,
    pub gicr: u64,
    pub gicr_size: u64,
    pub its: Option<u64>,
    pub its_size: u64,
    pub gicv2m: Option<u64>,
    pub gicv2m_size: u64,
    pub pl011: u64,
    pub pl011_size: u64,
    pub pl011_intid: u32,
    pub pl031: u64,
    pub pl031_size: u64,
    pub pl031_intid: u32,
    pub ecam: u64,
    pub ecam_size: u64,
    pub pci_mmio: u64,
    pub pci_mmio_size: u64,
    pub pci_intx_base: u32,
    pub pci_intx_count: u32,
}

impl Arm64MachineConfig {
    pub fn vmapple(ram_size: u64) -> Self {
        const MASK: u64 = MemoryLayout::GIB - 1;
        let base = RAM_BASE.saturating_add(ram_size).saturating_add(MASK) & !MASK;
        let mut cfg = Self::new(RAM_BASE, ram_size)
            .with_pool_room(base, (1u64 << 40).saturating_sub(base) & !MASK);
        cfg.profile = Arm64MachineProfile::Vmapple;
        cfg.entry_pc = vmapple_misc::FW_BASE;
        cfg.fdt_pa = 0;
        cfg
    }

    pub fn address_map(&self) -> Arm64AddressMap {
        let apple = self.profile == Arm64MachineProfile::Vmapple;
        let layout = MemoryLayout::vmapple_arm64();
        Arm64AddressMap {
            gicd: if apple { 0x1000_0000 } else { GICD_BASE },
            gicd_size: GICD_SIZE,
            gicr: if apple { 0x1001_0000 } else { GICR_BASE },
            gicr_size: if apple {
                4 << 20
            } else {
                GICR_FRAME_SIZE * u64::from(self.vcpu_count)
            },
            its: (!apple).then_some(ITS_BASE),
            its_size: if apple { 0 } else { ITS_SIZE },
            gicv2m: apple.then_some(crate::gic::v2m::BASE),
            gicv2m_size: if apple { 0x10000 } else { 0 },
            pl011: if apple { 0x2001_0000 } else { PL011_BASE },
            pl011_size: if apple { 0x10000 } else { PL011_SIZE },
            pl011_intid: pl011::UART_SPI_INTID,
            pl031: if apple { 0x2005_0000 } else { RTC_BASE },
            pl031_size: RTC_SIZE,
            pl031_intid: rtc::RTC_SPI_INTID,
            ecam: if apple {
                layout.pcie_ecam_base
            } else {
                ECAM_BASE
            },
            ecam_size: ECAM_SIZE,
            pci_mmio: PCI_MMIO_BASE,
            pci_mmio_size: PCI_MMIO_SIZE,
            pci_intx_base: 32,
            pci_intx_count: if apple { 16 } else { 128 },
        }
    }
}
impl Arm64AddressMap {
    pub(super) fn is_gic_write(self, pa: u64) -> bool {
        let hit = |base: u64, size| pa.wrapping_sub(base) < size;
        hit(self.gicd, self.gicd_size)
            || hit(self.gicr, self.gicr_size)
            || self.its.is_some_and(|base| hit(base, self.its_size))
            || self.gicv2m.is_some_and(|base| hit(base, self.gicv2m_size))
    }
}
