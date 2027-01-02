use super::super::state::{bad_state, read, write};
use super::*;
use fyrun_types::VmStateCodec;
use std::io::{Read, Write};

// No host handles or pending samples migrate. The cyclic DMA cursor does,
// so resume starts at the next guest byte, even in the middle of a BDLE.
impl VmStateCodec for HdaController {
    fn device_kind(&self) -> &'static str {
        "ich9-hda"
    }
    fn instance_id(&self) -> String {
        "00:1b.0".into()
    }
    fn state_version(&self) -> u32 {
        1
    }
    fn quiesce(&self) -> Result<()> {
        lock(&self.state)?.paused = true;
        self.output.reset(true);
        Ok(())
    }
    fn resume(&self) -> Result<()> {
        let mut s = lock(&self.state)?;
        if s.paused {
            self.irq.set_gsi_level(self.gsi, s.asserted)?;
        }
        s.paused = false;
        Ok(())
    }
    fn save_to(&self, w: &mut dyn Write) -> Result<()> {
        let s = lock(&self.state)?;
        if !s.paused {
            return Err(bad_state());
        }
        write(w, &s.command.to_le_bytes())?;
        write(w, &s.bar.to_le_bytes())?;
        write(w, &[s.line, s.responses, s.cursor.index])?;
        write(w, &s.cursor.offset.to_le_bytes())?;
        write(w, &s.cursor.frames.to_le_bytes())?;
        write(w, &s.cursor.start.to_le_bytes())?;
        write(w, &s.epoch.to_le_bytes())?;
        let c = &s.codec;
        write(w, &c.format.to_le_bytes())?;
        write(w, &[c.stream, c.pin, c.power, c.gain[0], c.gain[1]])?;
        write(w, &s.regs)
    }
    fn load_from(&self, v: u32, r: &mut dyn Read) -> Result<()> {
        if v != 1 {
            return Err(bad_state());
        }
        let command = u16::from_le_bytes(read(r)?);
        let bar = u64::from_le_bytes(read(r)?);
        let [line, responses, index] = read(r)?;
        let cursor = Cursor {
            index,
            offset: u32::from_le_bytes(read(r)?),
            frames: u64::from_le_bytes(read(r)?),
            start: u64::from_le_bytes(read(r)?),
        };
        let epoch = u64::from_le_bytes(read(r)?);
        let format = u16::from_le_bytes(read(r)?);
        let [stream, pin, power, left, right] = read(r)?;
        let codec = Codec {
            format,
            stream,
            pin,
            power,
            gain: [left, right],
        };
        let regs = read::<0xa0>(r)?;
        let reset = State::default().regs;
        for (p, b) in regs.iter().enumerate() {
            let allowed = match p {
                14 | 0x4d => 1,
                0x4a | 0x58 | 0x64..=0x67 | 0x84..=0x87 => 0xff,
                0x4b => 0x80,
                0x5d => 5,
                0x68 => 2,
                STS => 0x3c,
                _ => mask(p),
            };
            if (b ^ reset[p]) & !allowed != 0 {
                return Err(bad_state());
            }
        }
        if command & !0x406 != 0
            || bar & (BAR_SIZE - 1) != 0
            || pin & !0x40 != 0
            || power > 3
            || regs[SD] & 3 == 3
            || (regs[SD] & RUN != 0) != (regs[STS] & 0x20 != 0)
            || (regs[8] & 1 == 0 && regs != reset)
        {
            return Err(bad_state());
        }
        let mut s = lock(&self.state)?;
        if !s.paused {
            return Err(bad_state());
        }
        // Resume reasserts this source after the aggregate PCI INTx restore.
        let mut next = State {
            command,
            bar,
            line,
            regs,
            codec,
            cursor,
            responses,
            epoch,
            paused: true,
            asserted: false,
        };
        next.asserted = next.interrupt() & next.read32(0x20) & GIE != 0 && command & 0x400 == 0;
        *s = next;
        Ok(())
    }
}
