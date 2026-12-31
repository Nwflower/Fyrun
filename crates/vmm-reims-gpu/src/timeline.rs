//! Guest reads are plain aligned acquire loads. All admission bookkeeping
//! lives outside the page and is invisible to the guest.
use super::{error, vmstate::state};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use vmm_contracts::VmmError;

pub const TIMELINE_SLOTS: usize = (4096 - 64) / 8;
const MAGIC: [u8; 4] = *b"RTLP";
const STOP: u32 = 1 << 31;

#[repr(C, align(64))]
struct Header {
    magic: [u8; 4],
    version: u16,
    header_size: u16,
    slots: u32,
    reserved: u32,
    generation: AtomicU64,
    padding: [u8; 40],
}

/// Dedicated read-only guest mapping on little-endian hosts. Only the host
/// publishes. Standalone reset requires exclusive ownership.
#[repr(C, align(4096))]
pub struct TimelinePage {
    header: Header,
    fences: [AtomicU64; TIMELINE_SLOTS],
}

const _: () = {
    assert!(size_of::<TimelinePage>() == 4096);
    assert!(std::mem::offset_of!(TimelinePage, fences) == 64);
    assert!(std::mem::offset_of!(Header, generation) == 16);
};

impl Default for TimelinePage {
    fn default() -> Self {
        Self::new()
    }
}

impl TimelinePage {
    pub const fn new() -> Self {
        Self {
            header: Header {
                magic: MAGIC,
                version: 1,
                header_size: 64,
                slots: TIMELINE_SLOTS as u32,
                reserved: 0,
                generation: AtomicU64::new(0),
                padding: [0; 40],
            },
            fences: [const { AtomicU64::new(0) }; TIMELINE_SLOTS],
        }
    }

    pub fn generation(&self) -> u64 {
        self.header.generation.load(Ordering::Acquire)
    }

    fn slot(&self, slot: usize) -> Result<&AtomicU64, VmmError> {
        self.fences
            .get(slot)
            .ok_or_else(|| error("invalid GPU fence slot"))
    }

    pub fn poll(&self, slot: usize) -> Result<u64, VmmError> {
        Ok(self.slot(slot)?.load(Ordering::Acquire))
    }

    /// Publish completed work. Returns true only when the fence advanced.
    pub fn advance(&self, slot: usize, value: u64) -> Result<bool, VmmError> {
        Ok(self.slot(slot)?.fetch_max(value, Ordering::Release) < value)
    }

    pub fn reset(&mut self) {
        self.replace(&[0; TIMELINE_SLOTS]);
    }

    // Lifecycle owner has stopped guest access and drained publishers.
    fn replace(&self, values: &Values) {
        for (slot, &value) in self.fences.iter().zip(values) {
            slot.store(value, Ordering::Release);
        }
        self.header.generation.fetch_add(1, Ordering::Release);
    }
}

pub(super) type Values = [u64; TIMELINE_SLOTS];

/// Device-owned page and lock-free producer admission. Holding the Arc pins
/// the address, but cannot bypass reset, quiesce or close.
pub struct Timeline {
    page: Box<TimelinePage>,
    writers: AtomicU32,
}

impl Timeline {
    pub(super) fn new() -> Self {
        Self {
            page: Box::default(),
            writers: AtomicU32::new(0),
        }
    }

    /// Pin the owning Arc through unmap. Map exactly 4096 bytes read-only.
    pub fn as_ptr(&self) -> *const u8 {
        std::ptr::from_ref(self.page.as_ref()).cast()
    }

    pub fn poll(&self, slot: usize) -> Result<u64, VmmError> {
        self.page.poll(slot)
    }

    /// Capture at submission, never at completion.
    pub fn generation(&self) -> u64 {
        self.page.generation()
    }

    pub fn complete(&self, generation: u64, slot: usize, value: u64) -> Result<bool, VmmError> {
        self.writers
            .try_update(Ordering::Acquire, Ordering::Relaxed, |n| {
                (n < STOP - 1).then(|| n + 1)
            })
            .map_err(|_| error("GPU timeline stopped"))?;
        let result = if generation == self.generation() {
            self.page.advance(slot, value)
        } else {
            Err(error("stale GPU completion"))
        };
        self.writers.fetch_sub(1, Ordering::Release);
        result
    }

    // Only the exclusive lifecycle owner calls stop/start. Closing admission
    // and counting admitted publishers share one atomic modification order.
    pub(super) fn stop(&self) {
        self.writers.fetch_or(STOP, Ordering::AcqRel);
        while self.writers.load(Ordering::Acquire) != STOP {
            std::thread::yield_now();
        }
    }

    pub(super) fn start(&self) {
        // Unwinding a failed quiesce may also reopen an already live page.
        self.writers.fetch_and(!STOP, Ordering::Release);
    }

    pub(super) fn publish(&self, values: &Values) {
        self.page.replace(values);
    }

    pub(super) fn save(&self, w: &mut dyn Write) -> Result<(), VmmError> {
        w.write_all(&MAGIC).map_err(state)?;
        w.write_all(&(TIMELINE_SLOTS as u32).to_le_bytes())
            .map_err(state)?;
        for fence in &self.page.fences {
            w.write_all(&fence.load(Ordering::Acquire).to_le_bytes())
                .map_err(state)?;
        }
        Ok(())
    }

    pub(super) fn stage(version: u32, r: &mut dyn Read) -> Result<Values, VmmError> {
        let mut values = [0; TIMELINE_SLOTS];
        if version == 1 {
            return Ok(values);
        }
        let mut header = [0; 8];
        r.read_exact(&mut header).map_err(state)?;
        if header[..4] != MAGIC || header[4..] != (TIMELINE_SLOTS as u32).to_le_bytes() {
            return Err(state("invalid GPU timeline header"));
        }
        for value in &mut values {
            let mut bytes = [0; 8];
            r.read_exact(&mut bytes).map_err(state)?;
            *value = u64::from_le_bytes(bytes);
        }
        Ok(values)
    }
}
