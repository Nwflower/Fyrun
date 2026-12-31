//! Split ring. Snapshot each descriptor exactly once, even if the guest edits it concurrently.
use super::*;
use std::sync::atomic::{Ordering, fence};
use vmm_contracts::Gpa;

pub const GPU_MAX_BYTES: usize = 64 << 20;
pub const MAX_QUEUE: u16 = 256;
pub(in crate::virtio) const MAX_BYTES: usize = 16 << 20;
pub const INDIRECT_DESC: u64 = 1 << 28;
pub const EVENT_IDX: u64 = 1 << 29;

#[derive(Clone, Copy)]
pub(in crate::virtio) struct Queue {
    pub size: u16,
    pub vector: u16,
    pub enabled: bool,
    pub desc: u64,
    pub avail: u64,
    pub used: u64,
    pub cursor: u16,
    pub published: u16,
}
impl Default for Queue {
    fn default() -> Self {
        Self {
            size: MAX_QUEUE,
            vector: u16::MAX,
            enabled: false,
            desc: 0,
            avail: 0,
            used: 0,
            cursor: 0,
            published: 0,
        }
    }
}

pub fn need_event(event: u16, new: u16, old: u16) -> bool {
    new.wrapping_sub(event).wrapping_sub(1) < new.wrapping_sub(old)
}
pub(in crate::virtio) struct Dma<'a> {
    pub dev: &'a VirtioPci,
    pub epoch: u64,
    pub features: u64,
}
impl Dma<'_> {
    pub fn check(&self) -> Result<()> {
        let s = self.dev.lock()?;
        if s.epoch != self.epoch || !s.regs.running() {
            return Err(fault("cancelled DMA"));
        }
        Ok(())
    }
    fn write(&self, addr: u64, bytes: &[u8]) -> Result<()> {
        self.check()?;
        self.dev.mem.write_gpa(Gpa(addr), bytes)
    }
    fn store(&self, addr: u64, val: u16) -> Result<()> {
        self.check()?;
        self.dev.mem.store_u16_atomic(Gpa(addr), val)
    }
    fn probe(&self, addr: u64, len: usize, write: bool) -> Result<()> {
        addr.checked_add(len as u64)
            .ok_or_else(|| fault("GPA overflow"))?;
        if len != 0 {
            let prot = self.dev.mem.pin_range(Gpa(addr), len)?.prot();
            if (write && !prot.write) || (!write && !prot.read) {
                return Err(fault("DMA permissions"));
            }
        }
        Ok(())
    }
}
pub(in crate::virtio) struct Chain {
    pub head: u16,
    pub input: Vec<u8>,
    pub capacity: usize,
    pub readable: bool,
    outputs: Vec<(u64, usize)>,
}
pub(in crate::virtio) type Batch = Vec<(Chain, Vec<u8>)>;

impl Chain {
    fn parse(d: &Dma, q: &Queue, head: u16) -> Result<Self> {
        let mut result = Self {
            head,
            input: Vec::new(),
            capacity: 0,
            readable: false,
            outputs: Vec::new(),
        };
        let (mut base, mut count, mut index) = (q.desc, q.size, head);
        let mut indirect = false;
        let gpu = matches!(d.dev.backend, Backend::Gpu(_));
        let limit = if gpu { GPU_MAX_BYTES } else { MAX_BYTES };
        const MAX_INDIRECT: usize = 4096;
        // Keep the direct-ring fast path on the stack. Allocate the larger
        // bitmap only when the chain switches to an indirect table.
        let mut direct = [0u64; MAX_QUEUE as usize / 64];
        let mut table;
        let mut seen = &mut direct[..];
        let mut total = 0usize;
        loop {
            if index >= count {
                return Err(fault("descriptor index"));
            }
            let word = &mut seen[index as usize / 64];
            let bit = 1u64 << (index % 64);
            if *word & bit != 0 {
                return Err(fault("descriptor cycle"));
            }
            *word |= bit;
            let mut raw = [0; 16];
            d.dev
                .mem
                .read_gpa(Gpa(base + 16 * u64::from(index)), &mut raw)?;
            let addr = le64(&raw);
            let len = le32(&raw[8..]) as usize;
            let flags = le16(&raw[12..]);
            index = le16(&raw[14..]);
            if flags & 4 != 0 {
                if indirect
                    || d.features & INDIRECT_DESC == 0
                    || flags & 1 != 0
                    || len == 0
                    || !len.is_multiple_of(16)
                    || len / 16 > MAX_INDIRECT
                {
                    return Err(fault("invalid indirect table"));
                }
                d.probe(addr, len, false)?;
                (base, count, index) = (addr, (len / 16) as u16, 0);
                table = vec![0u64; (count as usize).div_ceil(64)];
                seen = &mut table;
                indirect = true;
                continue;
            }
            if len > limit - total {
                return Err(fault("chain too large"));
            }
            total += len;
            let write = flags & 2 != 0;
            d.probe(addr, len, write)?;
            if write {
                result.capacity += len;
                result.outputs.push((addr, len));
            } else {
                if !result.outputs.is_empty() {
                    return Err(fault("read after write descriptor"));
                }
                result.readable = true;
                let start = result.input.len();
                if matches!(d.dev.backend, Backend::Vsock(..)) && start + len > vsock::MAX_PACKET {
                    return Err(fault("oversized vsock chain"));
                }
                result.input.resize(start + len, 0);
                d.dev.mem.read_gpa(Gpa(addr), &mut result.input[start..])?;
            }
            if flags & 1 == 0 {
                return Ok(result);
            }
        }
    }
    fn scatter(&self, d: &Dma, mut bytes: &[u8]) -> Result<()> {
        if bytes.len() > self.capacity {
            return Err(fault("short writable chain"));
        }
        for &(addr, len) in &self.outputs {
            if bytes.is_empty() {
                break;
            }
            let n = bytes.len().min(len);
            d.write(addr, &bytes[..n])?;
            bytes = &bytes[n..];
        }
        Ok(())
    }
}
impl Queue {
    pub fn valid(&self) -> bool {
        let n = u64::from(self.size);
        n.is_power_of_two()
            && self.size <= MAX_QUEUE
            && self.desc.is_multiple_of(16)
            && self.avail.is_multiple_of(2)
            && self.used.is_multiple_of(4)
            && self.desc.checked_add(n * 16).is_some()
            && self.avail.checked_add(6 + n * 2).is_some()
            && self.used.checked_add(6 + n * 8).is_some()
    }
    pub fn peek(&self, d: &Dma, skip: u16) -> Result<Option<Chain>> {
        let m = &d.dev.mem;
        let mut idx = m.load_u16_atomic(Gpa(self.avail + 2))?;
        if idx.wrapping_sub(self.cursor) <= skip && d.features & EVENT_IDX != 0 {
            // Arm the next kick before rechecking, closing the empty-ring race.
            d.store(
                self.used + 4 + 8 * u64::from(self.size),
                self.cursor.wrapping_add(skip),
            )?;
            fence(Ordering::SeqCst);
            idx = m.load_u16_atomic(Gpa(self.avail + 2))?;
        }
        let count = idx.wrapping_sub(self.cursor);
        if count > self.size {
            return Err(fault("available ring overrun"));
        }
        if skip >= count {
            return Ok(None);
        }
        fence(Ordering::Acquire);
        let pos = self.cursor.wrapping_add(skip) % self.size;
        let head = m.load_u16_atomic(Gpa(self.avail + 4 + 2 * u64::from(pos)))?;
        Chain::parse(d, self, head).map(Some)
    }
    pub fn publish(&mut self, d: &Dma, batch: Batch) -> Result<bool> {
        let old = self.published;
        for (chain, bytes) in batch {
            chain.scatter(d, &bytes)?;
            let mut elem = [0; 8];
            elem[..4].copy_from_slice(&u32::from(chain.head).to_le_bytes());
            elem[4..].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
            d.write(
                self.used + 4 + 8 * u64::from(self.published % self.size),
                &elem,
            )?;
            self.published = self.published.wrapping_add(1);
            self.cursor = self.cursor.wrapping_add(1);
        }
        fence(Ordering::Release);
        d.store(self.used + 2, self.published)?;
        fence(Ordering::SeqCst);
        let m = &d.dev.mem;
        if d.features & EVENT_IDX != 0 {
            let event = m.load_u16_atomic(Gpa(self.avail + 4 + 2 * u64::from(self.size)))?;
            Ok(need_event(event, self.published, old))
        } else {
            Ok(m.load_u16_atomic(Gpa(self.avail))? & 1 == 0)
        }
    }
}
