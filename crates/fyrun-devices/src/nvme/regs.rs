//! BAR0 registers and queue doorbells, little-endian and BAR-relative.

use super::{
    COUNT, CompletionQueue, MAX_ALLOCATION, MQES, NVME_BAR0_SIZE, NvmeController, NvmeState,
    Queues, Ring, Status, VERSION,
};
use fyrun_types::{BusAccessResult, MmioHandler};
use std::sync::{Arc, Condvar, Mutex};

pub(super) const CAP: u64 = MQES as u64 | (1 << 16) | (20 << 24) | (1 << 37);
const EN: u32 = 1;
pub(super) const RDY: u32 = 1;
pub(super) const CFS: u32 = 2;
pub(super) const SHST_OCCURRING: u32 = 1 << 2;
const SHST_COMPLETE: u32 = 2 << 2;
pub(super) const SHST_MASK: u32 = 3 << 2;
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

    fn configure(&mut self, value: u32) -> (Option<u64>, bool) {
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
                self.epoch_io_failed = false;
                self.shutdown_request = None;
                self.last_shutdown_error = None;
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
                return (None, true);
            }
            return (None, false);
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
        if self.cc & SHN == 0 && self.csts & SHST_MASK == SHST_COMPLETE {
            self.csts &= !SHST_MASK;
        }
        if matches!((self.cc & SHN) >> 14, 1 | 2) && self.csts == RDY {
            // Mark shutdown occurring immediately so dequeue() stops fetching
            // new commands without blocking the vCPU MMIO thread on flush.
            self.csts = (self.csts & !SHST_MASK) | SHST_OCCURRING;
            return (Some(self.epoch), false);
        }
        (None, false)
    }

    fn write32(&mut self, offset: u64, value: u32, shutdown: &mut Option<u64>, reset: &mut bool) {
        let disabled = self.cc & EN == 0;
        match offset {
            0x0c => self.mask |= value,
            0x10 => self.mask &= !value,
            0x14 => {
                let (next_shutdown, did_reset) = self.configure(value);
                if next_shutdown.is_some() {
                    *shutdown = next_shutdown;
                }
                *reset |= did_reset;
            }
            0x24 if disabled => self.aqa = value & 0x0fff_0fff,
            0x28 | 0x2c if disabled => write_half(&mut self.asq, offset, value),
            0x30 | 0x34 if disabled => write_half(&mut self.acq, offset, value),
            _ => self.msix.write(offset, value),
        }
    }

    fn write(&mut self, offset: u64, words: &[[u8; 4]]) -> Result<(Option<u64>, bool), Status> {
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
            return Ok((None, false));
        }
        let mut shutdown = None;
        let mut reset = false;
        for (i, &word) in words.iter().enumerate() {
            self.write32(
                offset + 4 * i as u64,
                u32::from_le_bytes(word),
                &mut shutdown,
                &mut reset,
            );
        }
        Ok((shutdown, reset))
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

impl NvmeController {
    fn start_shutdown(&self, epoch: u64) {
        {
            let Ok(mut s) = self.state.lock() else {
                return;
            };
            if s.epoch != epoch || s.shutdown_exit {
                return;
            }
            s.shutdown_request = Some(epoch);
            self.drained.notify_all();
        }
        let mut slot = self
            .shutdown_worker
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if slot.is_some() {
            // Reuse the single managed shutdown worker thread per controller.
            return;
        }
        let state = self.state.clone();
        let drained = self.drained.clone();
        let block = self.block.clone();
        let needs_flush = self.has_vwc();
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let done_signal = done.clone();
        let spawn = std::thread::Builder::new()
            .name("nvme-shutdown".into())
            .spawn(move || {
                struct MarkDone(Arc<(Mutex<bool>, Condvar)>);
                impl Drop for MarkDone {
                    fn drop(&mut self) {
                        let (lock, cv) = &*self.0;
                        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
                        cv.notify_all();
                    }
                }
                let _done_guard = MarkDone(done_signal);
                loop {
                    let req_epoch = {
                        let Ok(mut s) = state.lock() else {
                            return;
                        };
                        loop {
                            if let Some(ep) = s.shutdown_request {
                                if s.epoch != ep
                                    || s.cc & EN == 0
                                    || s.csts & SHST_MASK != SHST_OCCURRING
                                    || !matches!(s.lifecycle, super::Lifecycle::Running)
                                {
                                    s.shutdown_request = None;
                                    continue;
                                }
                                if s.busy == 0 && !s.signaling {
                                    s.shutdown_request = None;
                                    s.shutting_down += 1;
                                    break ep;
                                }
                            } else if s.shutdown_exit {
                                return;
                            }
                            let Ok(next) = drained.wait(s) else {
                                return;
                            };
                            s = next;
                        }
                    };
                    let result = if needs_flush { block.flush() } else { Ok(()) };
                    let Ok(mut s) = state.lock() else {
                        return;
                    };
                    s.shutting_down = s.shutting_down.saturating_sub(1);
                    drained.notify_all();
                    if s.epoch != req_epoch
                        || s.cc & EN == 0
                        || s.csts & SHST_MASK != SHST_OCCURRING
                    {
                        continue;
                    }
                    let prior_error = s.epoch_io_failed || (s.csts & CFS != 0);
                    if prior_error || result.is_err() {
                        let msg = if let Err(err) = result {
                            format!("NVMe shutdown flush failed: {err}")
                        } else {
                            "NVMe shutdown failed after prior in-flight I/O error".into()
                        };
                        eprintln!("fyrun-devices: {msg}");
                        s.last_shutdown_error = Some(msg);
                        s.csts = (s.csts & !SHST_MASK) | CFS;
                    } else {
                        s.last_shutdown_error = None;
                        s.csts = (s.csts & !SHST_MASK) | SHST_COMPLETE;
                    }
                }
            });
        match spawn {
            Ok(handle) => {
                *slot = Some(super::ShutdownWorker {
                    handle: Some(handle),
                    done,
                });
            }
            Err(err) => {
                eprintln!("fyrun-devices: failed to spawn NVMe shutdown worker: {err}");
                if let Ok(mut s) = self.state.lock()
                    && s.epoch == epoch
                    && s.cc & EN != 0
                    && s.csts & SHST_MASK == SHST_OCCURRING
                {
                    s.shutdown_request = None;
                    s.csts = (s.csts & !SHST_MASK) | CFS;
                }
            }
        }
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
        if state.require_running().is_err() {
            return BusAccessResult::Fault;
        }
        let Ok((shutdown_epoch, did_reset)) = state.write(offset, data.as_chunks::<4>().0) else {
            return BusAccessResult::Fault;
        };
        drop(state);
        if did_reset {
            self.drained.notify_all();
        }
        if let Some(epoch) = shutdown_epoch {
            self.start_shutdown(epoch);
        }
        if self.service().is_err() {
            return BusAccessResult::Fault;
        }
        BusAccessResult::Handled
    }
}
