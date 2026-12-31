use super::vmstate::{invalid, io};
use super::*;
use sound::pcm::{Params, Phase, Progress};
use std::io::Read;
pub(in crate::virtio) struct Decoder<'a>(pub &'a [u8]);
impl<'a> Decoder<'a> {
    pub fn slice(&mut self, len: usize, max: usize) -> Result<&'a [u8]> {
        if len > max {
            return Err(invalid());
        }
        let (part, tail) = self.0.split_at_checked(len).ok_or_else(invalid)?;
        self.0 = tail;
        Ok(part)
    }
    pub fn take<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut x = [0; N];
        self.0.read_exact(&mut x).map_err(io)?;
        Ok(x)
    }
    pub fn byte(&mut self) -> Result<u8> {
        Ok(self.take::<1>()?[0])
    }
    pub fn boolean(&mut self) -> Result<bool> {
        match self.byte()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(invalid()),
        }
    }
    pub fn word(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.take()?))
    }
    pub fn dword(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take()?))
    }
    pub fn qword(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take()?))
    }
    pub fn vector(&mut self, vectors: usize) -> Result<u16> {
        let v = self.word()?;
        if v != u16::MAX && v as usize >= vectors {
            return Err(invalid());
        }
        Ok(v)
    }
    pub fn queue(&mut self, vectors: usize) -> Result<Queue> {
        let q = Queue {
            size: self.word()?,
            vector: self.vector(vectors)?,
            enabled: self.boolean()?,
            desc: self.qword()?,
            avail: self.qword()?,
            used: self.qword()?,
            cursor: self.word()?,
            published: self.word()?,
        };
        if !q.size.is_power_of_two()
            || q.size > MAX_QUEUE
            || q.cursor != q.published
            || (q.enabled && !q.valid())
            || (!q.enabled && q.cursor != 0)
        {
            return Err(invalid());
        }
        Ok(q)
    }
    pub fn pcm(&mut self, dir: AudioDirection, regs: &Regs) -> Result<Pcm> {
        let phase = match self.byte()? {
            0 => return Ok(Pcm::default()),
            1 => Phase::Configured,
            2 => Phase::Prepared,
            3 => Phase::Running,
            4 => Phase::Stopped,
            5 => Phase::Released,
            _ => return Err(invalid()),
        };
        let params = Params::parse(&self.take::<16>()?).map_err(|_| invalid())?;
        let mut pcm = Pcm {
            phase,
            params: Some(params),
            progress: None,
        };
        // Absence of a tail also accepts v1 snapshots without partial I/O.
        if !self.0.is_empty() {
            let rx = dir == AudioDirection::Input;
            let q = &regs.queues[if rx { 3 } else { 2 }];
            let head = self.word()?;
            let size = self.dword()? as usize;
            let offset = self.dword()? as usize;
            if !pcm.open()
                || !q.enabled
                || head >= q.size
                || size > params.buffer as usize
                || size > queue::MAX_BYTES - 12
                || offset >= size
                || !size.is_multiple_of(params.frame())
                || !offset.is_multiple_of(params.frame())
                || self.0.len() != if rx { offset } else { 0 }
            {
                return Err(invalid());
            }
            pcm.progress = Some(Progress {
                head,
                size,
                offset,
                captured: self.0.to_vec(),
            });
            self.0 = &[];
        }
        Ok(pcm)
    }
}
