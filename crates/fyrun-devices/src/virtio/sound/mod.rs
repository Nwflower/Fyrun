mod backend;
pub(super) mod pcm;

pub use backend::{AudioBackend, AudioDirection, AudioFormat, PcmSampleFormat};

use super::*;
use pcm::{Params, Phase, Progress};

const OK: u32 = 0x8000;
pub(super) const BAD_MSG: u32 = 0x8001;
pub(super) const NOT_SUPP: u32 = 0x8002;
const IO_ERR: u32 = 0x8003;
const INFO: u32 = 0x100;
const SET_PARAMS: u32 = 0x101;
const PREPARE: u32 = 0x102;
const RELEASE: u32 = 0x103;
const START: u32 = 0x104;
const STOP: u32 = 0x105;

impl Pcm {
    pub fn process(
        &mut self,
        b: &dyn AudioBackend,
        dir: AudioDirection,
        i: usize,
        c: Chain,
        d: &Dma,
    ) -> Result<Batch> {
        let data = match i {
            0 if c.capacity >= 4 => self.control(b, dir, &c.input, c.capacity, d)?,
            // No jacks or optional event features. Leave the guest buffers posted.
            1 if c.input.is_empty() && c.capacity >= 8 => return Ok(vec![]),
            2 | 3 if c.capacity >= 8 => {
                let Some(data) = self.transfer(b, dir, i, &c)? else {
                    return Ok(vec![]);
                };
                data
            }
            _ => return Err(fault("invalid sound response buffer")),
        };
        Ok(vec![(c, data)])
    }
    fn control(
        &mut self,
        b: &dyn AudioBackend,
        dir: AudioDirection,
        input: &[u8],
        cap: usize,
        d: &Dma,
    ) -> Result<Vec<u8>> {
        if input.len() < 4 {
            return Ok(BAD_MSG.to_le_bytes().to_vec());
        }
        let cmd = le32(input);
        if !(INFO..=STOP).contains(&cmd) {
            return Ok(NOT_SUPP.to_le_bytes().to_vec());
        }
        if input.len() < 8 || le32(&input[4..]) != 0 {
            return Ok(BAD_MSG.to_le_bytes().to_vec());
        }
        if cmd == INFO {
            if input.len() != 16 || le32(&input[8..]) != 1 || le32(&input[12..]) != 32 || cap < 36 {
                return Ok(BAD_MSG.to_le_bytes().to_vec());
            }
            let mut out = vec![0; 36];
            out[..4].copy_from_slice(&OK.to_le_bytes());
            out[12..20].copy_from_slice(&((1u64 << 5) | (1 << 19)).to_le_bytes());
            out[20..28].copy_from_slice(&((1u64 << 6) | (1 << 7)).to_le_bytes());
            out[28..31].copy_from_slice(&[u8::from(dir == AudioDirection::Input), 1, 2]);
            return Ok(out);
        }
        let status = self.transition(b, cmd, &input[8..], d, dir)?;
        Ok(status.to_le_bytes().to_vec())
    }
    fn release(&mut self, b: &dyn AudioBackend, d: &Dma, dir: AudioDirection) -> Result<u32> {
        if self.open() {
            d.dev.retire_periods(d, dir)?;
            self.progress = None;
            d.check()?;
            if b.close_stream().is_err() {
                return Ok(IO_ERR);
            }
        }
        self.phase = Phase::Released;
        Ok(OK)
    }
    fn transition(
        &mut self,
        b: &dyn AudioBackend,
        cmd: u32,
        body: &[u8],
        d: &Dma,
        dir: AudioDirection,
    ) -> Result<u32> {
        use Phase::*;
        if cmd != SET_PARAMS && !body.is_empty() {
            return Ok(BAD_MSG);
        }
        match (cmd, self.phase) {
            (SET_PARAMS, Idle | Configured | Released | Prepared) => {
                let params = match Params::parse(body) {
                    Ok(p) => p,
                    Err(code) => return Ok(code),
                };
                if self.phase == Prepared && self.release(b, d, dir)? != OK {
                    return Ok(IO_ERR);
                }
                self.params = Some(params);
                self.phase = Configured;
            }
            (PREPARE, Configured | Stopped | Prepared | Released) => {
                let Some(params) = self.params else {
                    return Ok(BAD_MSG);
                };
                if !self.open() && b.open_stream(params.audio()).is_err() {
                    return Ok(IO_ERR);
                }
                self.phase = Prepared;
            }
            (START, Prepared | Stopped) => self.phase = Running,
            (STOP, Running) => self.phase = Stopped,
            (RELEASE, Prepared | Stopped | Configured) => return self.release(b, d, dir),
            _ => return Ok(BAD_MSG),
        }
        Ok(OK)
    }
    fn transfer(
        &mut self,
        b: &dyn AudioBackend,
        dir: AudioDirection,
        i: usize,
        c: &Chain,
    ) -> Result<Option<Vec<u8>>> {
        let rx = i == 3;
        let n = c.capacity - 8;
        let size = if rx {
            n
        } else {
            c.input.len().saturating_sub(4)
        };
        let valid = rx == (dir == AudioDirection::Input)
            && c.input.len() >= 4
            && le32(&c.input) == 0
            && (if rx { c.input.len() == 4 } else { n == 0 })
            && size != 0;
        let Some(p) = self
            .params
            .filter(|p| valid && size <= p.buffer as usize && size.is_multiple_of(p.frame()))
        else {
            if rx == (dir == AudioDirection::Input) && self.progress.is_some() {
                return Err(fault("PCM chain changed during transfer"));
            }
            return Ok(Some(completion(vec![0; n], IO_ERR)));
        };
        match self.phase {
            Phase::Prepared | Phase::Stopped => return Ok(None),
            Phase::Running => {}
            _ => return Ok(Some(completion(vec![0; n], IO_ERR))),
        }
        let mut work = self.progress.take().unwrap_or_else(|| Progress {
            head: c.head,
            size,
            offset: 0,
            captured: Vec::new(),
        });
        if work.head != c.head || work.size != size || work.offset >= size {
            return Err(fault("PCM head or length changed during transfer"));
        }
        let done = if rx {
            work.captured.resize(size, 0);
            b.read_frames(&mut work.captured[work.offset..])
        } else {
            b.write_frames(&c.input[4 + work.offset..])
        };
        let frames = match done {
            Err(_) => return Ok(Some(completion(vec![0; n], IO_ERR))),
            Ok(frames) if frames <= (size - work.offset) / p.frame() => frames,
            Ok(_) => return Err(fault("audio backend exceeded requested frame count")),
        };
        work.offset += frames * p.frame();
        if work.offset < size {
            work.captured.truncate(work.offset);
            self.progress = Some(work);
            return Ok(None);
        }
        Ok(Some(completion(work.captured, OK)))
    }
}
fn completion(mut data: Vec<u8>, status: u32) -> Vec<u8> {
    data.extend(status.to_le_bytes());
    data.extend(0u32.to_le_bytes());
    data
}
impl VirtioPci {
    // RELEASE must retire all outstanding periods before controlq completion.
    pub(super) fn retire_periods(&self, d: &Dma, dir: AudioDirection) -> Result<()> {
        let i = if dir == AudioDirection::Output { 2 } else { 3 };
        let mut q = self.lock()?.regs.queues[i];
        if !q.enabled {
            return Ok(());
        }
        for _ in 0..q.size {
            let Some(c) = q.peek(d, 0)? else { break };
            let n = c
                .capacity
                .checked_sub(8)
                .ok_or_else(|| fault("short PCM status"))?;
            let mut data = vec![0; c.capacity];
            data[n..n + 4].copy_from_slice(&IO_ERR.to_le_bytes());
            let signal = q.publish(d, vec![(c, data)])?;
            let mut s = self.lock()?;
            if d.epoch != s.epoch {
                return Err(fault("release cancelled"));
            }
            let vector = s.regs.queues[i].vector;
            s.regs.queues[i].cursor = q.cursor;
            s.regs.queues[i].published = q.published;
            if signal {
                s.regs.irq.raise(vector, false)
            }
        }
        Ok(())
    }
}
