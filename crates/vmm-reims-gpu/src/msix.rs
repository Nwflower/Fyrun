use super::{Host, error, lock, pci::Pci};
use vmm_contracts::{MsiMessage, VmmError};

pub(super) struct Msix {
    pub table: [u32; 4],
    pub pending: bool,
    enabled: bool,
    blocked: bool,
}

impl Default for Msix {
    fn default() -> Self {
        Self {
            table: [0, 0, 0, 1],
            pending: false,
            enabled: false,
            blocked: true,
        }
    }
}

impl Msix {
    pub fn configure(&mut self, pci: &Pci) -> Option<MsiMessage> {
        self.enabled = pci.control & 0x8000 != 0;
        self.blocked = pci.control & 0x4000 != 0 || pci.command & 4 == 0;
        if !self.enabled {
            self.pending = false;
        }
        self.take()
    }
    fn take(&mut self) -> Option<MsiMessage> {
        if !self.enabled || self.blocked || self.table[3] & 1 != 0 || !self.pending {
            return None;
        }
        self.pending = false;
        Some(MsiMessage {
            address: u64::from(self.table[0]) | (u64::from(self.table[1]) << 32),
            data: self.table[2],
        })
    }
    pub fn read(&self, offset: u64, data: &mut [u8]) {
        for (word, chunk) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let addr = offset + word as u64 * 4;
            let value = match addr {
                0x800..=0x80c => self.table[((addr - 0x800) / 4) as usize],
                0xc00 => u32::from(self.pending),
                _ => 0,
            };
            chunk.copy_from_slice(&value.to_le_bytes());
        }
    }
    pub fn write(&mut self, offset: u64, data: &[u8]) -> Option<MsiMessage> {
        for (word, chunk) in data.as_chunks::<4>().0.iter().enumerate() {
            let addr = offset + word as u64 * 4;
            if (0x800..=0x80c).contains(&addr) {
                let index = ((addr - 0x800) / 4) as usize;
                self.table[index] =
                    u32::from_le_bytes(*chunk) & if index == 3 { 1 } else { u32::MAX };
            }
        }
        self.take()
    }
}

impl Host {
    // Native interrupts do not take the device lifecycle lock. Fence through
    // the actual delivery, not just the point where the PBA bit was consumed.
    pub fn drain_interrupts(&self) -> Result<(), VmmError> {
        drop(
            self.irq_gate
                .write()
                .map_err(|_| error("GPU IRQ gate poisoned"))?,
        );
        Ok(())
    }

    pub fn interrupt(&self) -> Result<(), VmmError> {
        let _delivery = self
            .irq_gate
            .read()
            .map_err(|_| error("GPU IRQ gate poisoned"))?;
        if self.closed() {
            return Ok(());
        }
        if self.paused() {
            if let Some(stage) = lock(&self.restore)?.as_mut().filter(|s| s.local()) {
                stage.interrupt = true;
            }
            return Ok(());
        }
        let mut msix = lock(&self.msix)?;
        if !msix.enabled {
            return Ok(());
        }
        msix.pending = true;
        let msg = msix.take();
        drop(msix);
        self.signal(msg)
    }
    pub fn signal(&self, msg: Option<MsiMessage>) -> Result<(), VmmError> {
        if let Some(msg) = msg {
            self.irq
                .signal_msi(msg)
                .inspect_err(|e| self.fail(e.clone()))?;
        }
        Ok(())
    }
}
