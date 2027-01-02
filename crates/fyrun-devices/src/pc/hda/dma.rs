use super::*;
use fyrun_types::{AudioFormat, Gpa};

impl State {
    // Both rings have 8-bit indices. A doorbell can submit at most 255 commands.
    pub(super) fn commands(&mut self, mem: &dyn GuestMemory) {
        if self.paused
            || self.command & 4 == 0
            || self.regs[0x4b] != 0
            || self.regs[0x4c] & self.regs[0x5c] & RUN == 0
        {
            return;
        }
        let count = self.regs[0x48].wrapping_sub(self.regs[0x4a]);
        for _ in 0..count {
            let rp = self.regs[0x4a].wrapping_add(1);
            let wp = self.regs[0x58].wrapping_add(1);
            let mut cmd = [0; 4];
            let addr = self.base(0x40).checked_add(u64::from(rp) * 4);
            if addr.is_none_or(|a| mem.read_gpa(Gpa(a), &mut cmd).is_err()) {
                self.regs[0x4d] |= 1;
                self.regs[0x4c] &= !RUN;
                break;
            }
            let cmd = u32::from_le_bytes(cmd);
            self.regs[0x4a] = rp;
            if cmd >> 28 != 0 {
                continue;
            }
            let reply = u64::from(self.codec.verb(cmd)).to_le_bytes();
            let addr = self.base(0x50).checked_add(u64::from(wp) * 8);
            if addr.is_none_or(|a| mem.write_gpa(Gpa(a), &reply).is_err()) {
                self.regs[0x5d] |= 4;
                self.regs[0x5c] &= !RUN;
                break;
            }
            self.regs[0x58] = wp;
            self.responses = self.responses.wrapping_add(1);
            if self.responses == self.regs[0x5a] {
                self.responses = 0;
                self.regs[0x5d] |= 1;
            }
        }
    }
    fn transfer(&mut self, h: &HdaController) -> Option<()> {
        let fmt = self.read32(SD + 18) as u16;
        if !matches!(fmt, 0x10 | 0x11 | 0x4010 | 0x4011) {
            return None;
        }
        let format = AudioFormat {
            sample_rate_hz: if fmt & 0x4000 != 0 { 44100 } else { 48000 },
            channels: 1 + (fmt & 1) as u8,
            bits_per_sample: 16,
        };
        let frame = u32::from(format.channels) * 2;
        let rate = format.sample_rate_hz;
        let speed = if self.cursor.frames < u64::from(rate) * 4 {
            16
        } else {
            1
        };
        let mut budget = rate * speed / 1000;
        // BCIS is sticky. While the previous completion is outstanding,
        // accelerated DMA could lap the driver and replay an unrefilled
        // period before it can clear RUN. Only fetch what the mixer needs
        // in real time until W1C. Position-only drivers still make progress.
        if self.regs[STS] & BCIS != 0 {
            let elapsed = h.clock.now_ns().saturating_sub(self.cursor.start);
            let ms = elapsed / 1_000_000 + playback::LEAD.as_millis() as u64;
            let due = ms * u64::from(rate) / 1000;
            budget = u64::from(budget).min(due.saturating_sub(self.cursor.frames)) as u32;
            if budget == 0 {
                return Some(());
            }
        }
        let last = self.regs[SD + 12];
        let index = self.cursor.index;
        if last == 0 || index > last {
            return None;
        }
        let entry = self.base(SD + 24).checked_add(u64::from(index) * 16)?;
        let mut desc = [0; 16];
        h.mem.read_gpa(Gpa(entry), &mut desc).ok()?;
        let addr = u64::from_le_bytes(desc[..8].try_into().ok()?);
        let len = u32::from_le_bytes(desc[8..12].try_into().ok()?);
        let cbl = self.read32(SD + 8);
        let pos = self.read32(SD + 4);
        let offset = self.cursor.offset;
        let remaining = len.checked_sub(offset)?;
        let end = pos.checked_add(remaining)?;
        if remaining == 0
            || !remaining.is_multiple_of(frame)
            || addr & 127 != 0
            || addr.checked_add(u64::from(len)).is_none()
            || end > cbl
            || (index == last) != (end == cbl)
        {
            return None;
        }
        // One bounded service slice per 1 ms tick. Do not cross a BDLE in
        // the same tick: the firmware polls BCIS to refill the other half.
        let n = remaining.min(frame * budget);
        let mut buf = [0; 48 * 16 * 4];
        let pcm = &mut buf[..n as usize];
        h.mem.read_gpa(Gpa(addr + u64::from(offset)), pcm).ok()?;
        let next = if pos + n == cbl { 0 } else { pos + n };
        if self.regs[0x70] & 1 != 0 {
            h.mem
                .write_gpa(Gpa(self.base(0x70)), &next.to_le_bytes())
                .ok()?;
        }
        self.codec.amplify(self.regs[SD + 2] >> 4, fmt, pcm);
        h.output.enqueue(format, pcm);
        self.cursor.frames = self.cursor.frames.saturating_add(u64::from(n / frame));
        self.put(SD + 4, next);
        if n == remaining {
            self.cursor.index = if index == last { 0 } else { index + 1 };
            self.cursor.offset = 0;
            if desc[12] & 1 != 0 {
                self.regs[STS] |= BCIS;
            }
        } else {
            self.cursor.offset += n;
        }
        Some(())
    }
}

impl HdaController {
    /// Called by the PCI worker at its millisecond service deadline.
    pub fn poll(&self) -> Result<()> {
        let mut s = lock(&self.state)?;
        if s.paused || s.command & 4 == 0 || s.regs[SD] & RUN == 0 {
            return Ok(());
        }
        if s.transfer(self).is_none() {
            s.regs[STS] = (s.regs[STS] & !0x20) | DESE;
            s.regs[SD] &= !RUN;
        }
        s.update_irq(self)
    }
}
