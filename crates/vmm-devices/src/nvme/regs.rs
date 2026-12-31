//! BAR0 registers and queue doorbells, little-endian and BAR-relative.

use super::{
    COUNT, CompletionQueue, MAX_ALLOCATION, MQES, NVME_BAR0_SIZE, NvmeController, NvmeState,
    Queues, Ring, Status, VERSION,
};
use vmm_contracts::{BusAccessResult, MmioHandler};

pub(super) const CAP: u64 = MQES as u64 | (1 << 16) | (20 << 24) | (1 << 37);
const EN: u32 = 1;
pub(super) const RDY: u32 = 1;
pub(super) const CFS: u32 = 2;
const SHST_COMPLETE: u32 = 2 << 2;
const SHN: u32 = 3 << 14;

impl NvmeState {
    fn read32(&self, offset: u64) -> u32 {
        match offset {
            0 => CAP as u32,
            4 => (CAP >> 32) as u32,
            8 => VERSION,
            0x0c | 0x10 => self.mask,
            0x14 => self.cc,
            0x1c => self.csts,
            0x24 => self.aqa,
            0x28 => self.asq as u32,
            0x2c => (self.asq >> 32) as u32,
            0x30 => self.acq as u32,
            0x34 => (self.acq >> 32) as u32,
            _ => self.msix.read(offset),
        }
    }

    pub(super) fn admin_queues(&self) -> Result<Queues, Status> {
        // CSS, MPS and AMS must select NVM, 4 KiB and round robin.
        // Permit drivers that defer programming the I/O entry sizes.
        if self.cc & 0x3ff0 != 0 || !matches!((self.cc >> 16) & 0xff, 0 | 0x46) {
            return Err(Status::InvalidField);
        }
        let sq = Ring::new(self.asq, self.aqa as u16, 4095)?;
        let cq = Ring::new(self.acq, (self.aqa >> 16) as u16, 4095)?;
        Ok(Queues {
            target: 0,
            sq: Some(sq),
            cq: Some(CompletionQueue::new(cq, true, 0)),
        })
    }

    fn configure(&mut self, value: u32) {
        let was_enabled = self.cc & EN != 0;
        self.cc = if was_enabled && value & EN != 0 {
            // Queue geometry cannot change under live rings.
            (self.cc & !SHN) | (value & SHN)
        } else {
            value & 0x00ff_fff1
        };
        if self.cc & EN == 0 {
            if was_enabled {
                self.epoch = self.epoch.wrapping_add(1);
                self.queues.fill(Queues::default());
                self.cursor = 0;
                self.msix.pending = 0;
                self.allocated = false;
                self.async_cids.clear();
                self.features.fill(0);
                self.power = Default::default();
                self.features[7] = MAX_ALLOCATION;
                self.csts = 0;
                self.mask = 0;
            }
            return;
        }
        if !was_enabled {
            match self.admin_queues() {
                Ok(queues) => {
                    self.queues[0] = queues;
                    self.csts = RDY;
                }
                Err(_) => self.csts = CFS,
            }
        }
        if self.cc & SHN == 0 {
            self.csts &= !(3 << 2);
        }
        if matches!((self.cc & SHN) >> 14, 1 | 2) && self.csts == RDY {
            self.csts |= SHST_COMPLETE;
        }
    }

    fn write32(&mut self, offset: u64, value: u32) {
        let disabled = self.cc & EN == 0;
        match offset {
            0x0c => self.mask |= value,
            0x10 => self.mask &= !value,
            0x14 => self.configure(value),
            0x24 if disabled => self.aqa = value & 0x0fff_0fff,
            0x28 | 0x2c if disabled => write_half(&mut self.asq, offset, value),
            0x30 | 0x34 if disabled => write_half(&mut self.acq, offset, value),
            _ => self.msix.write(offset, value),
        }
    }

    fn write(&mut self, offset: u64, words: &[[u8; 4]]) -> Result<(), Status> {
        if (0x1000..0x2000).contains(&offset) {
            let qid = ((offset - 0x1000) / 8) as usize;
            if self.csts & RDY == 0 || qid >= COUNT {
                return Err(Status::InvalidQueueId);
            }
            let completion = offset & 4 != 0;
            self.queues[qid].doorbell(completion, words)?;
            if qid != 0 && !completion {
                self.power.wake();
                self.arm_idle_timer();
            }
            return Ok(());
        }
        for (i, &word) in words.iter().enumerate() {
            self.write32(offset + 4 * i as u64, u32::from_le_bytes(word));
        }
        Ok(())
    }
}

fn write_half(reg: &mut u64, offset: u64, value: u32) {
    let shift = (offset & 4) * 8;
    *reg = (*reg & !(0xffff_ffffu64 << shift)) | (u64::from(value) << shift);
}

fn access(offset: u64, len: usize) -> BusAccessResult {
    if offset >= NVME_BAR0_SIZE {
        BusAccessResult::Unmapped
    } else if !matches!(len, 4 | 8) || !offset.is_multiple_of(len as u64) {
        BusAccessResult::Fault
    } else {
        BusAccessResult::Handled
    }
}

impl MmioHandler for NvmeController {
    fn mmio_read(&self, offset: u64, data: &mut [u8]) -> BusAccessResult {
        let valid = access(offset, data.len());
        if valid != BusAccessResult::Handled {
            return valid;
        }
        let Ok(state) = self.state() else {
            return BusAccessResult::Fault;
        };
        if !state.pci.mem_space_enabled() {
            return BusAccessResult::Unmapped;
        }
        for (i, word) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            *word = state.read32(offset + 4 * i as u64).to_le_bytes();
        }
        BusAccessResult::Handled
    }

    fn mmio_write(&self, offset: u64, data: &[u8]) -> BusAccessResult {
        let valid = access(offset, data.len());
        if valid != BusAccessResult::Handled {
            return valid;
        }
        let Ok(mut state) = self.state() else {
            return BusAccessResult::Fault;
        };
        if !state.pci.mem_space_enabled() {
            return BusAccessResult::Unmapped;
        }
        if state.require_running().is_err() || state.write(offset, data.as_chunks::<4>().0).is_err()
        {
            return BusAccessResult::Fault;
        }
        drop(state);
        if self.service().is_err() {
            return BusAccessResult::Fault;
        }
        BusAccessResult::Handled
    }
}
