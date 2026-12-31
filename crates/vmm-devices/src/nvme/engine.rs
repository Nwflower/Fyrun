//! A worker reserves one CQ (including all SQs targeting it). Admin commands
//! run between I/O batches so queue deletion and cache changes cannot race I/O.
use super::{
    COUNT, Command, CompletionQueue, Lifecycle, NvmeController, NvmeState, Ring, Status, regs,
};
use std::time::{Duration, Instant};
use vmm_contracts::{Gpa, VmmError};

struct Work {
    epoch: u64,
    id: usize,
    target: usize,
    sq: Ring,
    cq: CompletionQueue,
    cache: bool,
}

impl NvmeState {
    fn dequeue(&mut self) -> Option<Work> {
        if !matches!(self.lifecycle, Lifecycle::Running)
            || !self.pci.bus_master_enabled()
            || self.csts != regs::RDY
            || self.busy & 1 != 0
        {
            return None;
        }
        for step in 0..COUNT {
            let id = if step == 0 {
                0
            } else {
                1 + (self.cursor + step - 1) % (COUNT - 1)
            };
            let Some(sq) = self.queues[id].sq else {
                continue;
            };
            let target = usize::from(self.queues[id].target);
            let cq = self.queues[target].cq?;
            if sq.used() == 0
                || cq.ring.used() == cq.ring.size - 1
                || self.busy & (1 << target) != 0
            {
                continue;
            }
            if id == 0 && self.busy != 0 {
                return None;
            }
            if id != 0 {
                self.power.wake();
                self.cursor = id % (COUNT - 1);
            }
            self.busy |= 1 << target;
            return Some(Work {
                epoch: self.epoch,
                id,
                target,
                sq,
                cq,
                cache: self.features[6] != 0,
            });
        }
        None
    }
}

/// Aggregate within a synchronous doorbell batch only. Always signal on
/// idle, error, admin completion or threshold, with no timer left armed.
#[derive(Default)]
struct Batch {
    count: [u16; COUNT],
    start: Option<Instant>,
}

impl Batch {
    fn defer(&mut self, work: &Work, feature: u32) -> bool {
        let threshold = u16::from(feature as u8);
        let time = feature >> 8;
        if work.id == 0 || !work.cq.ien || threshold == 0 || time == 0 {
            return false;
        }
        let n = &mut self.count[usize::from(work.cq.vector)];
        *n += 1;
        *n <= threshold
            && self.start.get_or_insert_with(Instant::now).elapsed()
                < Duration::from_micros(100 * u64::from(time))
    }
}

impl NvmeController {
    pub(super) fn service(&self) -> Result<(), VmmError> {
        let mut batch = Batch::default();
        loop {
            let work = self.state()?.dequeue();
            let Some(work) = work else {
                return self.update_irq();
            };
            let result = self.run(&work);
            let mut s = self.state()?;
            s.busy &= !(1 << work.target);
            self.drained.notify_all();
            if s.epoch == work.epoch {
                s.arm_idle_timer();
                match result {
                    Err(error) => {
                        s.csts |= regs::CFS;
                        drop(s);
                        self.update_irq()?;
                        return Err(error);
                    }
                    Ok(Status::Success) if batch.defer(&work, s.features[8]) => continue,
                    Ok(_) => {}
                }
            }
            batch = Batch::default();
            drop(s);
            self.update_irq()?;
        }
    }

    fn run(&self, work: &Work) -> Result<Status, VmmError> {
        let cmd = work.sq.fetch(self.mem.as_ref())?;
        let head = (work.sq.head + 1) % work.sq.size;
        {
            let mut s = self.state()?;
            if s.epoch != work.epoch {
                return Ok(Status::Success);
            }
            let sq = s.queues[work.id].sq.as_mut().ok_or_else(missing_queue)?;
            sq.head = head;
        }
        let result = if cmd.0[0] & 0xc300 != 0 {
            Err(Status::InvalidField)
        } else if work.id == 0 {
            self.admin(work.epoch, &cmd, work.cache)
        } else {
            self.io(&cmd, work.cache, work.epoch).map(Some)
        };
        let (value, status) = match result {
            Ok(None) => return Ok(Status::Success),
            Ok(Some(value)) => (value, Status::Success),
            Err(status) => (0, status),
        };
        self.publish(work, &cmd, head, value, status)?;
        Ok(status)
    }

    fn publish(
        &self,
        work: &Work,
        cmd: &Command,
        head: u16,
        value: u32,
        status: Status,
    ) -> Result<(), VmmError> {
        let ring = work.cq.ring;
        let addr = Gpa(ring.base.0 + u64::from(ring.tail) * 16);
        let mut entry = [0; 14];
        entry[..4].copy_from_slice(&value.to_le_bytes());
        entry[8..10].copy_from_slice(&head.to_le_bytes());
        entry[10..12].copy_from_slice(&(work.id as u16).to_le_bytes());
        entry[12..].copy_from_slice(&cmd.cid().to_le_bytes());
        let flags = ((status as u16) << 1) | u16::from(work.cq.phase);
        if self.state()?.epoch != work.epoch {
            return Ok(());
        }
        self.mem.write_gpa(addr, &entry)?;
        {
            let mut s = self.state()?;
            if s.epoch != work.epoch {
                return Ok(());
            }
            // Accept a polling guest's CQ head as soon as it observes P.
            let cq = s.queues[work.target]
                .cq
                .as_mut()
                .ok_or_else(missing_queue)?;
            cq.advance();
            cq.publishing = true;
        }
        let result = self.mem.store_u16_atomic(Gpa(addr.0 + 14), flags.to_le());
        let mut s = self.state()?;
        if s.epoch != work.epoch {
            return Ok(());
        }
        let cq = s.queues[work.target]
            .cq
            .as_mut()
            .ok_or_else(missing_queue)?;
        cq.publishing = false;
        if let Err(error) = result {
            cq.ring.tail = ring.tail;
            cq.phase = work.cq.phase;
            return Err(error);
        }
        if work.cq.ien && s.pci.msix_enabled() {
            s.msix.pending |= 1 << work.cq.vector;
        }
        s.logs.record(work.id as u16, cmd, status, flags);
        Ok(())
    }

    pub(super) fn current(&self, epoch: u64) -> Result<(), Status> {
        if self.state().map_err(|_| Status::Internal)?.epoch == epoch {
            Ok(())
        } else {
            Err(Status::Internal)
        }
    }
}

fn missing_queue() -> VmmError {
    VmmError::Device("NVMe lost reserved queue".into())
}
