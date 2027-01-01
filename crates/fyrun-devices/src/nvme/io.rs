//! Synchronous NVM commands. Geometry was validated at controller construction.

use super::{Command, MAX_TRANSFER, NvmeController, Status, prp};

impl NvmeController {
    pub(super) fn blocks(&self) -> u64 {
        self.caps.capacity_bytes / u64::from(self.caps.sector_size)
    }

    pub(super) fn record_io_failure(&self, epoch: u64) {
        if let Ok(mut s) = self.state.lock()
            && s.epoch == epoch
        {
            s.epoch_io_failed = true;
        }
    }

    pub(super) fn io(&self, cmd: &Command, cache: bool, epoch: u64) -> Result<u32, Status> {
        if !matches!(cmd.opcode(), 0..=2 | 9) {
            return Err(Status::InvalidOpcode);
        }
        if cmd.nsid() != 1 && !(cmd.opcode() == 0 && cmd.nsid() == u32::MAX) {
            return Err(Status::InvalidNamespace);
        }
        if cmd.opcode() == 0 {
            if self.has_vwc() && self.block.flush().is_err() {
                self.record_io_failure(epoch);
                return Err(Status::Internal);
            }
            return Ok(0);
        }
        if cmd.opcode() == 9 {
            return self.dataset(cmd, epoch, cache);
        }
        let write = cmd.opcode() == 1;
        if write && self.caps.read_only {
            return Err(Status::ReadOnly);
        }

        let slba = cmd.qword(10);
        let nlb = u64::from(cmd.0[12] as u16) + 1;
        if slba.checked_add(nlb).is_none_or(|end| end > self.blocks()) {
            return Err(Status::LbaRange);
        }
        let sector = u64::from(self.caps.sector_size);
        let len = nlb * sector;
        if len > MAX_TRANSFER as u64 {
            return Err(Status::InvalidField);
        }
        let mut data = vec![0; len as usize];
        let offset = slba * sector;
        let mem = self.mem.as_ref();
        if write {
            prp::read_from_prp(mem, cmd.prp1(), cmd.prp2(), &mut data)?;
            self.current(epoch)?;
            if self.block.write_at(offset, &data).is_err() {
                self.record_io_failure(epoch);
                return Err(Status::Internal);
            }
            if self.has_vwc()
                && (!cache || cmd.0[12] & (1 << 30) != 0)
                && self.block.flush().is_err()
            {
                self.record_io_failure(epoch);
                return Err(Status::Internal);
            }
        } else {
            self.block
                .read_at(offset, &mut data)
                .map_err(|_| Status::Internal)?;
            self.current(epoch)?;
            prp::scatter(mem, cmd.prp1(), cmd.prp2(), &data, || self.current(epoch))?;
        }
        Ok(0)
    }

    fn dataset(&self, cmd: &Command, epoch: u64, cache: bool) -> Result<u32, Status> {
        if cmd.0[10] > 0xff || cmd.0[11] & !7 != 0 {
            return Err(Status::InvalidField);
        }
        if cmd.0[11] & 4 == 0 {
            return Ok(0);
        }
        if self.caps.read_only {
            return Err(Status::ReadOnly);
        }
        let count = usize::from(cmd.0[10] as u8) + 1;
        let mut raw = vec![[0; 16]; count];
        prp::read_from_prp(
            self.mem.as_ref(),
            cmd.prp1(),
            cmd.prp2(),
            raw.as_flattened_mut(),
        )?;
        // Validate the entire list before issuing any destructive operation.
        let mut ranges = Vec::with_capacity(count);
        let sector = u64::from(self.caps.sector_size);
        for range in raw {
            let [_, n, low, high] = range.as_chunks::<4>().0 else {
                return Err(Status::Internal);
            };
            let n = u64::from(u32::from_le_bytes(*n));
            let start =
                u64::from(u32::from_le_bytes(*low)) | (u64::from(u32::from_le_bytes(*high)) << 32);
            if n == 0 {
                continue;
            }
            if start.checked_add(n).is_none_or(|end| end > self.blocks()) {
                return Err(Status::LbaRange);
            }
            ranges.push((start * sector, n * sector));
        }
        if self.caps.supports_trim && !ranges.is_empty() {
            for (start, len) in ranges {
                self.current(epoch)?;
                if self.block.discard(start, len).is_err() {
                    self.record_io_failure(epoch);
                    return Err(Status::Internal);
                }
            }
            if self.has_vwc() && !cache {
                self.current(epoch)?;
                if self.block.flush().is_err() {
                    self.record_io_failure(epoch);
                    return Err(Status::Internal);
                }
            }
        }
        Ok(0)
    }
}
