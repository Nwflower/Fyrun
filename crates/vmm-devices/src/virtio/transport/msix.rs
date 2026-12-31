use super::*;
use vmm_contracts::MsiMessage;

pub(in crate::virtio) const MIN_VECTORS: usize = 5;
pub(in crate::virtio) const ENABLE: u16 = 1 << 15;
const MASK_ALL: u16 = 1 << 14;
#[derive(Clone, Default)]
pub(in crate::virtio) struct Interrupts {
    pub control: u16,
    pub table: Vec<[u8; 16]>,
    pub pba: u64,
    pub isr: u8,
}
impl Interrupts {
    pub fn raise(&mut self, vector: u16, config: bool) {
        if self.control & ENABLE == 0 {
            self.isr |= if config { 3 } else { 1 };
        } else if (vector as usize) < self.table.len() {
            self.pba |= 1 << vector;
        }
    }
    fn take(&mut self) -> Option<(usize, MsiMessage)> {
        if self.control & (ENABLE | MASK_ALL) != ENABLE {
            return None;
        }
        for (i, row) in self.table.iter().enumerate() {
            if self.pba & (1 << i) != 0 && row[12] & 1 == 0 {
                self.pba &= !(1 << i);
                return Some((
                    i,
                    MsiMessage {
                        address: le64(row),
                        data: le32(&row[8..]),
                    },
                ));
            }
        }
        None
    }
}
impl Regs {
    pub fn level(&self) -> bool {
        self.irq.control & ENABLE == 0 && self.command & 0x400 == 0 && self.irq.isr != 0
    }
}
impl VirtioPci {
    // A reentrant ISR read or table write updates the target state. The outer
    // dispatcher reconciles it after the callback, without recursively delivering.
    pub(in crate::virtio) fn deliver(&self) -> Result<()> {
        let mut s = self.lock()?;
        if s.delivering || s.paused {
            return Ok(());
        }
        s.delivering = true;
        loop {
            let level = s.regs.level();
            let msg = if s.line != level {
                None
            } else if let Some(m) = s.regs.irq.take() {
                Some(m)
            } else {
                break;
            };
            let epoch = s.epoch;
            drop(s);
            let result = match msg {
                Some((_, m)) => self.sink.signal_msi(m),
                None => self.sink.set_gsi_level(self.gsi, level),
            };
            s = self.lock()?;
            if let Err(e) = result {
                if let Some((i, _)) = msg
                    && epoch == s.epoch
                {
                    s.regs.irq.pba |= 1 << i
                }
                s.delivering = false;
                return Err(e);
            }
            if msg.is_none() {
                s.line = level
            }
        }
        s.delivering = false;
        Ok(())
    }
}
