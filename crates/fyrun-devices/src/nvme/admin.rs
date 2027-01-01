//! Admin queue commands for a single namespace and up to 16 I/O queue pairs.

use super::{
    AERL, Command, CompletionQueue, MAX_ALLOCATION, MAX_IO_QUEUES, MDTS, MQES, NvmeController,
    NvmeState, Ring, Status, VERSION, pci::VID, power, prp,
};

const REVISION: &[u8; 8] = b"1.0     ";

fn ascii(field: &mut [u8], text: &[u8]) {
    field.fill(b' ');
    field[..text.len()].copy_from_slice(text);
}

fn identify_controller(data: &mut [u8; 4096], cache: bool, identity: u8) {
    data[0..2].copy_from_slice(&VID.to_le_bytes());
    data[2..4].copy_from_slice(&VID.to_le_bytes());
    let serial = format!("REIMS{:014}", identity + 1);
    ascii(&mut data[4..24], serial.as_bytes());
    ascii(&mut data[24..64], b"Reims NVMe Controller");
    data[64..72].copy_from_slice(REVISION);
    data[77] = MDTS;
    data[78..80].copy_from_slice(&1u16.to_le_bytes());
    data[80..84].copy_from_slice(&VERSION.to_le_bytes());
    data[111] = 1; // I/O controller
    data[258] = 3; // ACL
    data[259] = AERL;
    data[260] = 3; // One read-only firmware slot.
    data[266..268].copy_from_slice(&0x157u16.to_le_bytes()); // WCTEMP, kelvin
    power::identify(data);
    data[512] = 0x66;
    data[513] = 0x44;
    data[516..520].copy_from_slice(&1u32.to_le_bytes());
    data[520] = 1 << 2; // DSM only. Discard cannot guarantee Write Zeroes.
    data[525] = u8::from(cache);
    let nqn = format!("nqn.2026-12.io.reims:nvme{identity}");
    data[768..768 + nqn.len()].copy_from_slice(nqn.as_bytes());
}

impl NvmeController {
    fn identify(&self, cmd: &Command, epoch: u64) -> Result<(), Status> {
        let mut data = [0; 4096];
        match cmd.0[10] as u8 {
            1 => identify_controller(&mut data, self.has_vwc(), self.identity),
            2 => {
                if cmd.nsid() == 0 {
                    data[..4].copy_from_slice(&1u32.to_le_bytes());
                } else if cmd.nsid() >= u32::MAX - 1 {
                    return Err(Status::InvalidNamespace);
                }
            }
            0 | 3 if cmd.nsid() != 1 => return Err(Status::InvalidNamespace),
            0 => {
                for field in data[..24].as_chunks_mut::<8>().0 {
                    field.copy_from_slice(&self.blocks().to_le_bytes());
                }
                data[99] = u8::from(self.caps.read_only);
                data[130] = self.caps.sector_size.trailing_zeros() as u8;
            }
            3 => {
                data[..4].copy_from_slice(&[3, 16, 0, 0]);
                data[4..20]
                    .copy_from_slice(&0x961fa158_0e73_48cc_88d2_f31e9479b1e0u128.to_be_bytes());
                data[19] ^= self.identity;
            }
            _ => return Err(Status::InvalidField),
        }
        prp::scatter(self.mem.as_ref(), cmd.prp1(), cmd.prp2(), &data, || {
            self.current(epoch)
        })
    }

    fn log_page(&self, cmd: &Command, logs: Logs, epoch: u64) -> Result<(), Status> {
        let numd = (cmd.0[10] >> 16) | ((cmd.0[11] & 0xffff) << 16);
        let len = (u64::from(numd) + 1) * 4;
        let offset = cmd.qword(12);
        let smart = logs.smart();
        let mut firmware = [0; 512];
        firmware[0] = 1;
        firmware[8..16].copy_from_slice(REVISION);
        let page: &[u8] = match cmd.0[10] as u8 {
            1 => &logs.error,
            2 => &smart,
            3 => &firmware,
            _ => return Err(Status::InvalidLog),
        };
        if !offset.is_multiple_of(4)
            || offset
                .checked_add(len)
                .is_none_or(|end| end > page.len() as u64)
        {
            return Err(Status::InvalidField);
        }
        prp::scatter(
            self.mem.as_ref(),
            cmd.prp1(),
            cmd.prp2(),
            &page[offset as usize..][..len as usize],
            || self.current(epoch),
        )
    }

    pub(super) fn admin(
        &self,
        epoch: u64,
        cmd: &Command,
        cache: bool,
    ) -> Result<Option<u32>, Status> {
        let mut state = self.state().map_err(|_| Status::Internal)?;
        if state.epoch != epoch {
            return Ok(None);
        }
        if state.async_cids.contains(&cmd.cid()) {
            return Err(Status::CommandIdConflict);
        }
        match cmd.opcode() {
            0 | 1 | 4 | 5 => state.manage(cmd)?,
            2 => {
                let logs = state.logs;
                drop(state);
                self.log_page(cmd, logs, epoch)?;
            }
            6 => {
                drop(state);
                self.identify(cmd, epoch)?;
            }
            8 => return Ok(Some(1)), // Command Not Aborted
            9 | 10 => {
                let fid = cmd.0[10] as u8;
                if fid == 6 && !self.has_vwc() {
                    return Err(Status::InvalidField);
                }
                if cmd.opcode() == 10 && cmd.0[10] & !0x7ff != 0 {
                    return Err(Status::InvalidField);
                }
                if cmd.opcode() == 9 && cmd.0[10] >> 31 != 0 && matches!(fid, 2 | 6 | 7 | 12) {
                    return Err(Status::FeatureNotSaveable);
                }
                if fid == 12 {
                    drop(state);
                    return self.apst(cmd, epoch).map(Some);
                }
                if cache && cmd.opcode() == 9 && cmd.0[10] == 6 && cmd.0[11] == 0 {
                    drop(state);
                    if self.block.flush().is_err() {
                        self.record_io_failure(epoch);
                        return Err(Status::Internal);
                    }
                    state = self.state().map_err(|_| Status::Internal)?;
                    if state.epoch != epoch {
                        return Ok(None);
                    }
                }
                return state.feature(cmd).map(Some);
            }
            12 => {
                if state.async_cids.len() > usize::from(AERL) {
                    return Err(Status::AsyncLimit);
                }
                state.async_cids.push(cmd.cid());
                return Ok(None);
            }
            _ => return Err(Status::InvalidOpcode),
        }
        Ok(Some(0))
    }
}

impl NvmeState {
    fn feature(&mut self, cmd: &Command) -> Result<u32, Status> {
        let fid = usize::from(cmd.0[10] as u8);
        let mask = match fid {
            1 => 0xffff_ff07,
            2 => 0xff,
            6 => 1,
            7 | 11 => u32::MAX,
            8 => 0xffff,
            _ => return Err(Status::InvalidField),
        };
        if cmd.opcode() == 10 {
            return match (cmd.0[10] >> 8) & 7 {
                0 if fid == 2 => Ok(self.power.current()),
                0 => Ok(self.features[fid]),
                1 | 2 => Ok(if fid == 7 { MAX_ALLOCATION } else { 0 }),
                3 => Ok(4), // changeable, controller-wide, not saveable
                _ => Err(Status::InvalidField),
            };
        }
        let value = cmd.0[11];
        if cmd.0[10] >> 8 != 0 || value & !mask != 0 {
            return Err(Status::InvalidField);
        }
        if fid == 2 {
            return self.power.set(value);
        }
        if fid == 7 {
            if self.allocated {
                return Err(Status::Sequence);
            }
            let sq = value as u16;
            let cq = (value >> 16) as u16;
            if sq == u16::MAX || cq == u16::MAX {
                return Err(Status::InvalidField);
            }
            let limit = |n: u16| u32::from(n.min(MAX_IO_QUEUES - 1));
            let result = limit(sq) | limit(cq) << 16;
            self.features[7] = result;
            self.allocated = true;
            return Ok(result);
        }
        self.features[fid] = value;
        Ok(0)
    }

    fn manage(&mut self, cmd: &Command) -> Result<(), Status> {
        let qid = cmd.0[10] as u16;
        let completion = cmd.opcode() & 4 != 0;
        let limit = if completion {
            (self.features[7] >> 16) as u16
        } else {
            self.features[7] as u16
        };
        if qid == 0 || qid > limit + 1 {
            return Err(Status::InvalidQueueId);
        }
        let index = usize::from(qid);
        match cmd.opcode() {
            0 => {
                self.queues[index].sq.take().ok_or(Status::InvalidQueueId)?;
                self.queues[index].target = 0;
                return Ok(());
            }
            4 => {
                if self
                    .queues
                    .iter()
                    .any(|q| q.sq.is_some() && q.target == qid)
                {
                    return Err(Status::InvalidQueueDeletion);
                }
                self.queues[index].cq.take().ok_or(Status::InvalidQueueId)?;
                return Ok(());
            }
            1 if self.queues[index].sq.is_some() => return Err(Status::InvalidQueueId),
            5 if self.queues[index].cq.is_some() => return Err(Status::InvalidQueueId),
            _ => {}
        }
        let flags = cmd.0[11];
        if flags & 1 == 0 {
            return Err(Status::InvalidField);
        }
        let ring = Ring::new(cmd.prp1(), (cmd.0[10] >> 16) as u16, MQES)?;
        let target = (flags >> 16) as u16;
        if cmd.opcode() == 1 {
            if target == 0
                || target > MAX_IO_QUEUES
                || self.queues[usize::from(target)].cq.is_none()
            {
                return Err(Status::InvalidCompletionQueue);
            }
            self.queues[index].target = target;
            self.queues[index].sq = Some(ring);
        } else {
            if target > MAX_IO_QUEUES || (target != 0 && !self.pci.msix_enabled()) {
                return Err(Status::InvalidVector);
            }
            self.queues[index].cq = Some(CompletionQueue::new(ring, flags & 2 != 0, target));
        }
        self.allocated = true;
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(super) struct Logs {
    pub error: [u8; 64],
    pub reads: u64,
    pub writes: u64,
}

impl Default for Logs {
    fn default() -> Self {
        Self {
            error: [0; 64],
            reads: 0,
            writes: 0,
        }
    }
}

impl Logs {
    fn count(&self) -> u64 {
        u64::from_le_bytes(self.error.as_chunks::<8>().0[0])
    }

    fn smart(&self) -> [u8; 512] {
        let mut page = [0; 512];
        page[3] = 100;
        page[1..3].copy_from_slice(&308u16.to_le_bytes());
        page[64..72].copy_from_slice(&self.reads.to_le_bytes());
        page[80..88].copy_from_slice(&self.writes.to_le_bytes());
        // NVMe 1.4c Fig. 198, bytes 191:176. Temperature time starts at 192.
        page[176..192].copy_from_slice(&u128::from(self.count()).to_le_bytes());
        page
    }

    pub fn record(&mut self, id: u16, cmd: &Command, status: Status, flags: u16) {
        if status != Status::Success {
            let next = self.count().saturating_add(1);
            self.error[..8].copy_from_slice(&next.to_le_bytes());
            self.error[8..10].copy_from_slice(&id.to_le_bytes());
            self.error[10..12].copy_from_slice(&cmd.cid().to_le_bytes());
            self.error[12..14].copy_from_slice(&flags.to_le_bytes());
            self.error[14..16].fill(0xff);
            self.error[16..24]
                .copy_from_slice(&if id == 0 { 0 } else { cmd.qword(10) }.to_le_bytes());
            self.error[24..28].copy_from_slice(&cmd.nsid().to_le_bytes());
        } else if id != 0 {
            match cmd.opcode() {
                1 => self.writes = self.writes.saturating_add(1),
                2 => self.reads = self.reads.saturating_add(1),
                _ => {}
            }
        }
    }
}
