//! Writable PCI state. Sizing probes affect reads only, never the decoded addresses.
use super::{
    BAR2_REGION_SIZE, BAR5_SIZE, Layout, Live, PCI_DEVICE_ID, PCI_VENDOR_ID, ReimsGpu, error, lock,
};
use vmm_contracts::{Gpa, VmmError};

const SIZES: [u64; 6] = [
    Layout::BAR0_REGISTERS_SIZE,
    0,
    BAR2_REGION_SIZE,
    0,
    Layout::BAR4_DOORBELLS_SIZE,
    BAR5_SIZE,
];
pub(super) const ROM: usize = 6;
pub(super) type Targets = [Option<Gpa>; ROM + 1];

#[derive(Default, Clone, Copy)]
pub(super) struct Pci {
    pub command: u32,
    pub control: u32,
    pub bars: [u32; ROM + 1],
    pub probes: u32,
}

impl Live {
    fn wide_bar4(&self) -> bool {
        self.mmio64.is_some() && self.scanouts.is_none()
    }

    pub(super) fn topology(&self) -> u32 {
        u32::from(self.scanouts.is_some())
            | (u32::from(self.wide_bar4()) << 1)
            | self.rom.len() as u32
    }

    pub(super) fn bar_words(&self) -> usize {
        ROM + usize::from(!self.rom.is_empty())
    }

    fn mask(&self, index: usize) -> u32 {
        match index {
            3 => u32::MAX,
            5 if self.wide_bar4() => u32::MAX,
            5 if self.scanouts.is_none() => 0,
            ROM => (self.rom.len() as u32).wrapping_neg() | u32::from(!self.rom.is_empty()),
            _ => (SIZES[index] as u32).wrapping_neg(),
        }
    }

    fn flags(&self, index: usize) -> u32 {
        match index {
            2 => 0xc,
            4 if self.wide_bar4() => 4,
            5 if self.scanouts.is_some() => 8,
            _ => 0,
        }
    }
}

fn bar_index(reg: u16) -> usize {
    if reg == 0x30 {
        ROM
    } else {
        usize::from((reg - 0x10) / 4)
    }
}

impl Pci {
    fn read(&self, reg: u16, live: &Live) -> u32 {
        match reg {
            0 => u32::from(PCI_VENDOR_ID) | (u32::from(PCI_DEVICE_ID) << 16),
            4 => self.command | 0x0010_0000,
            8 => u32::from(Layout::PCI_CLASS) << 16,
            0x10..=0x24 | 0x30 => {
                let i = bar_index(reg);
                let address = if self.probes & (1 << i) != 0 {
                    live.mask(i) & if i == ROM { !1 } else { u32::MAX }
                } else {
                    self.bars[i]
                };
                address | live.flags(i)
            }
            0x34 => 0x40,
            0x40 => 0x5011 | (self.control << 16),
            0x44 => Layout::BAR0_MSIX_OFFSET as u32,
            0x48 => 0xc00,
            0x50 => 0x0002_0010, // PCIe v2 endpoint, end of chain
            0x54 => 0x8000,      // Role-based error reporting, 128-byte payload
            0x5c => 0x11,        // Gen1 x1
            0x60 => 0x0011_0000, // Negotiated speed and width
            0x7c => 2,           // Supported speed vector
            0x80 => 1,           // Target speed
            _ => 0,
        }
    }

    pub fn validate(&self, live: &Live) -> Result<(), VmmError> {
        if self.command & !6 != 0
            || self.control & !0xc000 != 0
            || self.probes >> live.bar_words() != 0
            || self
                .bars
                .iter()
                .enumerate()
                .any(|(i, v)| v & !live.mask(i) != 0)
        {
            return Err(error("invalid GPU PCI state"));
        }
        Ok(())
    }

    pub fn targets(&self, live: &Live) -> Result<Targets, VmmError> {
        let mut result = [None; ROM + 1];
        if self.command & 2 == 0 {
            return Ok(result);
        }
        let window = live.mem.layout();
        let mut used = Vec::with_capacity(5);
        for i in [0, 2, 4, 5, ROM] {
            if (i == 5 && live.scanouts.is_none()) || (i == ROM && self.bars[i] & 1 == 0) {
                continue;
            }
            let mut start = u64::from(self.bars[i]);
            let wide = i == 2 || (i == 4 && live.wide_bar4());
            if wide {
                start |= u64::from(self.bars[i + 1]) << 32;
            }
            let size = if i == ROM {
                start &= !1;
                live.rom.len() as u64
            } else {
                SIZES[i]
            };
            if start == 0 {
                continue;
            }
            let end = start
                .checked_add(size)
                .ok_or_else(|| error("BAR overflow"))?;
            let low = start >= window.pci_mmio32_base
                && end <= window.pci_mmio32_base + window.pci_mmio32_size
                && end <= 1 << 32;
            let high = wide
                && live
                    .mmio64
                    .as_ref()
                    .is_some_and(|range| start >= range.start && end <= range.end);
            if !(low || high) || used.iter().any(|&(a, b)| start < b && a < end) {
                return Err(error(format!("invalid GPU BAR{i} window at {start:#x}")));
            }
            used.push((start, end));
            result[i] = Some(Gpa(start));
        }
        Ok(result)
    }
}

fn access(offset: u16, width: usize) -> Result<(u16, u32, u32), VmmError> {
    if offset >= 4096 || !matches!(width, 1 | 2 | 4) || !usize::from(offset).is_multiple_of(width) {
        return Err(error("invalid GPU configuration access"));
    }
    Ok((
        offset & !3,
        u32::from(offset & 3) * 8,
        u32::MAX >> (32 - width * 8),
    ))
}

impl ReimsGpu {
    pub fn config_read(&self, offset: u16, width: usize) -> Result<u32, VmmError> {
        let (reg, shift, mask) = access(offset, width)?;
        self.access(|live| Ok((lock(&live.pci)?.read(reg, live) >> shift) & mask))
    }

    pub fn config_write(&self, offset: u16, width: usize, value: u32) -> Result<(), VmmError> {
        let (reg, shift, bits) = access(offset, width)?;
        if self.host.paused() {
            return Err(error("GPU quiesced"));
        }
        // A config change can retire an aperture or mask an in-flight MSI.
        // Serialize it with this function's exits, including old bus snapshots.
        self.exclusive(|live| {
            if live.quiesced {
                return Err(error("GPU quiesced"));
            }
            let mut pci = lock(&live.pci)?;
            let mut next = *pci;
            let merge = |old: u32| (old & !(bits << shift)) | ((value & bits) << shift);
            match reg {
                4 => next.command = merge(pci.command) & 6,
                0x40 => next.control = (merge(pci.control << 16) >> 16) & 0xc000,
                0x10..=0x24 | 0x30 => {
                    let i = bar_index(reg);
                    let writable = live.mask(i);
                    if writable == 0 {
                        return Ok(());
                    }
                    if width == 4 && (value == u32::MAX || (i == ROM && value == !0x7ff)) {
                        pci.probes |= 1 << i;
                        return Ok(());
                    }
                    next.probes &= !(1 << i);
                    next.bars[i] = merge(pci.bars[i]) & writable;
                }
                _ => return Ok(()),
            }
            if next.bars != pci.bars || (next.command ^ pci.command) & 2 != 0 {
                let mut bars = lock(&self.host.bars)?;
                if let Err(e) = bars.reconcile(&self.host, live, &next) {
                    if let Err(rollback) = bars.reconcile(&self.host, live, &pci) {
                        self.host
                            .fail(error(format!("{e}, BAR rollback: {rollback}")));
                    }
                    return Err(e);
                }
            }
            *pci = next;
            let msg = lock(&self.host.msix)?.configure(&next);
            drop(pci);
            self.host.drain_interrupts()?;
            self.host.signal(msg)
        })
    }
}
