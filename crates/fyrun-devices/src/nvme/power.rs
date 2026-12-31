//! NVMe 1.4c §§5.21.1.2, 5.21.1.12 and 8.4. PS1 is logical only.
use super::{Command, NvmeController, NvmeState, Status, prp};
use std::time::Instant;

const TABLE_SIZE: usize = 32 * 8;
const PS1: u32 = 1;

pub(super) fn identify(data: &mut [u8; 4096]) {
    data[263] = PS1 as u8; // NPSS, zero based
    data[265] = 1; // APSTA
    let ps0 = &mut data[2048..2080];
    ps0[..2].copy_from_slice(&250u16.to_le_bytes()); // 0.01 W units
    let ps1 = &mut data[2080..2112];
    ps1[..2].copy_from_slice(&10u16.to_le_bytes());
    ps1[3] = 1 << 1; // NOPS
    ps1[4..8].copy_from_slice(&10u32.to_le_bytes()); // ENLAT, microseconds
    ps1[8..12].copy_from_slice(&10u32.to_le_bytes()); // EXLAT
}

#[derive(Default)]
pub(super) struct Power {
    pm: u32,
    enabled: bool,
    entries: [u32; 2],
    idle_ms: u32,
    since: Option<Instant>,
}

fn valid_pm(pm: u32) -> bool {
    pm & 31 <= PS1 && pm >> 5 <= 2
}

fn valid_entry(entry: u32) -> bool {
    entry == 0 || (entry & 0xff == PS1 << 3 && entry >> 8 != 0)
}

impl Power {
    fn timeout(&self) -> u32 {
        if self.enabled && self.pm & 31 == 0 {
            self.entries[0] >> 8
        } else {
            0
        }
    }

    fn restart(&mut self) {
        self.since = None;
        self.idle_ms = 0;
    }

    pub(super) fn wake(&mut self) {
        self.pm &= !31;
        self.restart();
    }

    pub(super) fn set(&mut self, pm: u32) -> Result<u32, Status> {
        if !valid_pm(pm) {
            return Err(Status::InvalidField);
        }
        self.pm = pm;
        self.restart();
        Ok(0)
    }

    // Only Get Features and VMState can observe a transition before the
    // next I/O doorbell wakes us. No timer callback or host sleep is needed.
    fn update(&mut self, pause: bool) {
        if let Some(start) = self.since {
            let elapsed = start.elapsed().as_millis() + u128::from(self.idle_ms);
            if elapsed >= u128::from(self.timeout()) {
                self.pm |= PS1;
                self.restart();
            } else if pause {
                self.since = None;
                self.idle_ms = elapsed as u32; // bounded by the 24-bit timeout
            }
        }
    }

    pub(super) fn current(&mut self) -> u32 {
        self.update(false);
        self.pm
    }

    pub(super) fn pause(&mut self) {
        self.update(true);
    }

    // Use previously zero v1 feature words, preserving all queue offsets.
    pub(super) fn encode(&self, mut f: [u32; 12]) -> [u32; 12] {
        f[0] = u32::from(self.enabled);
        f[2] = self.pm;
        f[3..5].copy_from_slice(&self.entries);
        f[5] = self.idle_ms;
        f
    }

    pub(super) fn decode(f: &mut [u32; 12]) -> Option<Self> {
        let power = Self {
            enabled: f[0] == 1,
            pm: f[2],
            entries: [f[3], f[4]],
            idle_ms: f[5],
            since: None,
        };
        if f[0] > 1
            || !valid_pm(power.pm)
            || !power.entries.into_iter().all(valid_entry)
            || (power.idle_ms != 0 && power.idle_ms >= power.timeout())
        {
            return None;
        }
        f[0] = 0;
        f[2..6].fill(0);
        Some(power)
    }
}

impl NvmeState {
    fn io_idle(&self) -> bool {
        self.busy & !1 == 0
            && self.queues[1..]
                .iter()
                .all(|q| q.sq.is_none_or(|sq| sq.used() == 0))
    }

    pub(super) fn arm_idle_timer(&mut self) {
        if self.power.timeout() != 0 && self.power.since.is_none() && self.io_idle() {
            self.power.since = Some(Instant::now());
        }
    }

    pub(super) fn valid_idle_timer(&self) -> bool {
        self.power.idle_ms == 0 || self.io_idle()
    }
}

impl NvmeController {
    pub(super) fn apst(&self, cmd: &Command, epoch: u64) -> Result<u32, Status> {
        let set = cmd.opcode() == 9;
        let sel = cmd.0[10] >> 8;
        if set && (sel != 0 || cmd.0[11] > 1) || sel > 3 {
            return Err(Status::InvalidField);
        }
        if sel == 3 {
            return Ok(4);
        }
        if !cmd.prp1().is_multiple_of(4) {
            return Err(Status::PrpOffset);
        }
        // Figure 293 requires a physically contiguous 256-byte buffer.
        let last = cmd
            .prp1()
            .checked_add(TABLE_SIZE as u64 - 1)
            .ok_or(Status::InvalidField)?;
        let mask = !(prp::PAGE as u64 - 1);
        if cmd.prp1() & mask != last & mask && cmd.prp2() != last & mask {
            return Err(Status::InvalidField);
        }
        let mut table = [0; TABLE_SIZE];
        if set {
            prp::read_from_prp(self.mem.as_ref(), cmd.prp1(), cmd.prp2(), &mut table)?;
            let words = table.as_chunks::<4>().0;
            let entries = [u32::from_le_bytes(words[0]), u32::from_le_bytes(words[2])];
            if !entries.into_iter().all(valid_entry)
                || words[1] != [0; 4]
                || table[12..].iter().any(|&b| b != 0)
            {
                return Err(Status::InvalidField);
            }
            let mut s = self.state().map_err(|_| Status::Internal)?;
            if s.epoch != epoch {
                return Err(Status::Internal);
            }
            s.power.update(false);
            s.power.enabled = cmd.0[11] == 1;
            s.power.entries = entries;
            s.power.restart();
            return Ok(0);
        }
        let mut enabled = false;
        if sel == 0 {
            let s = self.state().map_err(|_| Status::Internal)?;
            enabled = s.power.enabled;
            for (slot, entry) in table.as_chunks_mut::<8>().0.iter_mut().zip(s.power.entries) {
                slot[..4].copy_from_slice(&entry.to_le_bytes());
            }
        }
        prp::scatter(self.mem.as_ref(), cmd.prp1(), cmd.prp2(), &table, || {
            self.current(epoch)
        })?;
        Ok(u32::from(enabled))
    }
}
