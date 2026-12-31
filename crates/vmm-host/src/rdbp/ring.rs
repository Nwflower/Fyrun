//! One page-aligned 2a mapping. Geometry and our cursor for each ring stay private.
use super::*;
use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};
use vmm_contracts::RDBP_DESCRIPTOR_BYTES as WIDTH;

const LINE: usize = 64;
const HEADER: usize = 4 * LINE;

pub(super) struct Layout {
    depth: usize,
    queues: u16,
    arena: usize,
    bytes: usize,
}

impl Layout {
    pub fn new(h: &RdbpHandshake) -> io::Result<Self> {
        h.validate().map_err(invalid)?;
        let depth = usize::from(h.ring_depth);
        Ok(Self {
            depth,
            queues: h.queue_count,
            arena: HEADER + 2 * depth * WIDTH,
            bytes: h.arena_bytes as usize,
        })
    }
    pub fn size(&self) -> usize {
        (self.arena + self.bytes).next_multiple_of(crate::HOST_PAGE_SIZE)
    }
    fn slot_size(&self) -> usize {
        self.bytes / self.depth
    }
    fn check(&self, d: &RdbpDescriptor) -> io::Result<()> {
        if d.region_id != 0
            || d.queue_id >= self.queues
            || d.offset
                .checked_add(u64::from(d.length))
                .is_none_or(|end| end > self.bytes as u64)
        {
            return Err(invalid("invalid RDBP queue, region or payload range"));
        }
        Ok(())
    }
}

struct Mapping {
    region: SharedRegion,
    layout: Layout,
}

impl Mapping {
    fn index(&self, offset: usize) -> &AtomicU32 {
        // SAFETY: All callers pass a fixed 64-byte line in the 256-byte header.
        // The page-aligned mapping outlives the reference. Only atomic access is used.
        unsafe { AtomicU32::from_ptr(self.region.as_ptr().add(offset).cast()) }
    }
    fn bytes(&self, offset: usize, len: usize) -> io::Result<&[AtomicU8]> {
        if offset < HEADER
            || offset
                .checked_add(len)
                .is_none_or(|n| n > self.region.len())
        {
            return Err(invalid("outside RDBP mapping"));
        }
        // SAFETY: Checked live byte range outside the u32 indices. Atomic bytes
        // avoid creating shared Rust slices over externally mutable plain data.
        Ok(unsafe { std::slice::from_raw_parts(self.region.as_ptr().add(offset).cast(), len) })
    }
    fn write(&self, offset: usize, data: &[u8]) -> io::Result<()> {
        for (dst, src) in self.bytes(offset, data.len())?.iter().zip(data) {
            dst.store(*src, Ordering::Relaxed);
        }
        Ok(())
    }
    fn read(&self, offset: usize, out: &mut [u8]) -> io::Result<()> {
        for (src, dst) in self.bytes(offset, out.len())?.iter().zip(out) {
            *dst = src.load(Ordering::Relaxed);
        }
        Ok(())
    }
    fn payload(&self, d: &RdbpDescriptor) -> io::Result<Vec<u8>> {
        self.layout.check(d)?;
        let mut bytes = vec![0; d.length as usize];
        self.read(self.layout.arena + d.offset as usize, &mut bytes)?;
        Ok(bytes)
    }
}

/// The same layout is used for both directions. Each process owns only one
/// cursor per ring. A peer cannot redirect a local write by moving that cursor.
#[derive(Default)]
struct Cursor<const BASE: usize>(u32);
type SubmissionRing = Cursor<0>;
type CompletionRing = Cursor<{ 2 * LINE }>;

impl<const BASE: usize> Cursor<BASE> {
    fn slot(&self, m: &Mapping) -> usize {
        let first = if BASE == 0 { 0 } else { m.layout.depth };
        HEADER + (first + (self.0 as usize % m.layout.depth)) * WIDTH
    }
    fn check_push(&self, m: &Mapping) -> io::Result<()> {
        let used = self.0.wrapping_sub(m.index(BASE).load(Ordering::Acquire));
        if used > m.layout.depth as u32 {
            return Err(invalid("corrupt ring head"));
        }
        if used == m.layout.depth as u32 {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        Ok(())
    }
    fn push(&mut self, m: &Mapping, d: RdbpDescriptor) -> io::Result<()> {
        self.check_push(m)?;
        m.write(self.slot(m), &d.to_le_bytes())?;
        self.0 = self.0.wrapping_add(1);
        m.index(BASE + LINE).store(self.0, Ordering::Release);
        Ok(())
    }
    fn pop(&mut self, m: &Mapping) -> io::Result<Option<RdbpDescriptor>> {
        let ready = m
            .index(BASE + LINE)
            .load(Ordering::Acquire)
            .wrapping_sub(self.0);
        if ready > m.layout.depth as u32 {
            return Err(invalid("corrupt ring tail"));
        }
        if ready == 0 {
            return Ok(None);
        }
        let mut snapshot = [0; WIDTH];
        m.read(self.slot(m), &mut snapshot)?;
        self.0 = self.0.wrapping_add(1);
        m.index(BASE).store(self.0, Ordering::Release);
        Ok(Some(RdbpDescriptor::from_le_bytes(&snapshot)))
    }
}

pub(super) struct Rings {
    map: Mapping,
    submissions: SubmissionRing,
    completions: CompletionRing,
    epoch: u64,
}
impl Rings {
    pub fn new(layout: Layout, region: SharedRegion, epoch: u64) -> io::Result<Self> {
        if region.len() != layout.size() {
            return Err(invalid("RDBP mapping size"));
        }
        Ok(Self {
            map: Mapping { region, layout },
            submissions: SubmissionRing::default(),
            completions: CompletionRing::default(),
            epoch,
        })
    }
    pub fn next_request(&mut self) -> io::Result<Option<Packet>> {
        let Some(d) = self.submissions.pop(&self.map)? else {
            return Ok(None);
        };
        if d.epoch != self.epoch {
            return Err(invalid("stale submission"));
        }
        Ok(Some((d, self.map.payload(&d)?)))
    }
    pub fn write_payload(&self, d: &RdbpDescriptor, data: &[u8]) -> io::Result<()> {
        self.map.layout.check(d)?;
        if data.len() != d.length as usize {
            return Err(invalid("RDBP payload length mismatch"));
        }
        self.map
            .write(self.map.layout.arena + d.offset as usize, data)
    }
    pub fn complete(&mut self, d: RdbpDescriptor) -> io::Result<()> {
        self.completions.push(&self.map, d)
    }
}

pub(super) struct HostRings {
    rings: Rings,
    free: Vec<usize>,
    active: Vec<Option<RdbpDescriptor>>,
    sequence: u64,
}
impl HostRings {
    pub fn create(h: &RdbpHandshake, epoch: u64) -> io::Result<Self> {
        let layout = Layout::new(h)?;
        let depth = layout.depth;
        let region = SharedRegion::new(layout.size()).map_err(io::Error::other)?;
        Ok(Self {
            rings: Rings::new(layout, region, epoch)?,
            free: (0..depth).rev().collect(),
            active: vec![None; depth],
            sequence: 1,
        })
    }
    pub fn region(&self) -> &SharedRegion {
        &self.rings.map.region
    }
    pub fn submit(&mut self, mut d: RdbpDescriptor, data: &[u8]) -> io::Result<RdbpDescriptor> {
        let layout = &self.rings.map.layout;
        let &slot = self.free.last().ok_or(io::ErrorKind::WouldBlock)?;
        if data.len() > layout.slot_size() {
            return Err(invalid("request exceeds RDBP slot"));
        }
        // Lower bits identify the private lease. Never reuse a request ID within this epoch.
        d.request_id = self
            .sequence
            .checked_mul(layout.depth as u64)
            .ok_or_else(|| invalid("RDBP sequence exhausted"))?
            | slot as u64;
        d.epoch = self.rings.epoch;
        d.offset = (slot * layout.slot_size()) as u64;
        d.length = data.len() as u32;
        self.rings.write_payload(&d, data)?;
        self.rings.submissions.push(&self.rings.map, d)?;
        self.sequence += 1;
        self.free.pop();
        self.active[slot] = Some(d);
        Ok(d)
    }
    pub fn take(&mut self) -> io::Result<Option<Packet>> {
        let Some(d) = self.rings.completions.pop(&self.rings.map)? else {
            return Ok(None);
        };
        let layout = &self.rings.map.layout;
        layout.check(&d)?;
        let slot = d.request_id as usize % layout.depth;
        let owner = self.active[slot].ok_or_else(|| invalid("unowned completion"))?;
        if d.epoch != self.rings.epoch
            || owner.request_id != d.request_id
            || d.queue_id != owner.queue_id
            || d.offset != owner.offset
            || d.length as usize > layout.slot_size()
        {
            return Err(invalid("stale or mismatched RDBP completion"));
        }
        let data = self.rings.map.payload(&d)?;
        self.active[slot] = None;
        self.free.push(slot);
        Ok(Some((d, data)))
    }
    pub fn fail_all(&mut self) -> Vec<u64> {
        self.active
            .iter_mut()
            .filter_map(Option::take)
            .map(|d| d.request_id)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_wrap_and_corrupt_peer_indices() {
        let layout = Layout {
            depth: 16,
            queues: 1,
            arena: HEADER + 32 * WIDTH,
            bytes: 4096,
        };
        let region = SharedRegion::new(layout.size()).unwrap();
        let m = Mapping { region, layout };
        let mut writer = Cursor::<0>(u32::MAX);
        let mut reader = Cursor::<0>(u32::MAX);
        m.index(0).store(u32::MAX, Ordering::Release);
        m.index(LINE).store(u32::MAX, Ordering::Release);
        assert_eq!(reader.pop(&m).unwrap(), None);
        for i in 0..16 {
            writer
                .push(
                    &m,
                    RdbpDescriptor {
                        request_id: i,
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        assert_eq!(
            writer.check_push(&m).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        for i in 0..16 {
            assert_eq!(reader.pop(&m).unwrap().unwrap().request_id, i);
        }
        m.index(0).store(16, Ordering::Release);
        m.index(LINE).store(32, Ordering::Release);
        assert_eq!(
            writer.check_push(&m).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            reader.pop(&m).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
