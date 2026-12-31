//! Lock-free snapshot-swapped MMIO and x86 I/O port routing bus.
//!
//! Uses immutable sorted interval tables
//! published atomically via `RwLock<Arc<BusSnapshot>>`. Readers clone the snapshot `Arc` under a
//! brief shared read guard and release the guard *before* dispatching to device handlers, ensuring
//! zero exclusive locks during MMIO/PIO execution and safe concurrent PCI BAR reprogramming.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use vmm_contracts::{BusAccessResult, Gpa, IoPortHandler, MmioHandler, VmmError};

/// Opaque identifier for a registered MMIO or I/O port aperture.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BusRegionId(pub u64);

/// Immutable MMIO aperture entry stored in [`MmioRouter`].
#[derive(Clone)]
pub struct MmioEntry {
    pub id: BusRegionId,
    pub base: Gpa,
    pub size: u64,
    pub handler: Arc<dyn MmioHandler>,
}

impl MmioEntry {
    fn end(&self) -> Result<u64, VmmError> {
        self.base.0.checked_add(self.size).ok_or_else(|| {
            VmmError::Device(format!(
                "MMIO range overflow: base={:#x} size={:#x}",
                self.base.0, self.size
            ))
        })
    }
}

/// Immutable x86 I/O port aperture entry stored in [`IoPortRouter`].
#[derive(Clone)]
pub struct IoPortEntry {
    pub id: BusRegionId,
    pub base: u16,
    pub size: u16,
    pub handler: Arc<dyn IoPortHandler>,
}

impl IoPortEntry {
    fn end(&self) -> Result<u32, VmmError> {
        let end = u32::from(self.base) + u32::from(self.size);
        if end > 0x1_0000 {
            return Err(VmmError::Device(format!(
                "I/O port range overflow: base={:#x} size={:#x}",
                self.base, self.size
            )));
        }
        Ok(end)
    }
}

/// Immutable sorted, non-overlapping MMIO interval table (`O(log N)` binary search).
#[derive(Clone, Default)]
pub struct MmioRouter {
    entries: Vec<MmioEntry>,
}

impl MmioRouter {
    pub fn from_entries(mut entries: Vec<MmioEntry>) -> Result<Self, VmmError> {
        for entry in &entries {
            if entry.size == 0 {
                return Err(VmmError::Device(format!(
                    "zero-sized MMIO registration at {:#x}",
                    entry.base.0
                )));
            }
            entry.end()?;
        }
        entries.sort_by_key(|e| e.base.0);
        for pair in entries.windows(2) {
            let prev_end = pair[0].end()?;
            if prev_end > pair[1].base.0 {
                return Err(VmmError::Device(format!(
                    "overlapping MMIO [{:#x}..{:#x}) and [{:#x}..{:#x})",
                    pair[0].base.0,
                    prev_end,
                    pair[1].base.0,
                    pair[1].end()?
                )));
            }
        }
        Ok(Self { entries })
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn entries(&self) -> &[MmioEntry] {
        &self.entries
    }

    fn lookup(&self, gpa: Gpa, len: usize) -> Result<Option<(&MmioEntry, u64)>, BusAccessResult> {
        let len_u64 = u64::try_from(len).map_err(|_| BusAccessResult::Fault)?;
        let access_end = gpa.0.checked_add(len_u64).ok_or(BusAccessResult::Fault)?;
        let idx = self.entries.partition_point(|e| e.base.0 <= gpa.0);
        if idx > 0 {
            let entry = &self.entries[idx - 1];
            let entry_end = entry.base.0.saturating_add(entry.size);
            if gpa.0 < entry_end {
                return if access_end <= entry_end {
                    Ok(Some((entry, gpa.0 - entry.base.0)))
                } else {
                    Err(BusAccessResult::Fault)
                };
            }
        }
        if idx < self.entries.len() && access_end > self.entries[idx].base.0 {
            return Err(BusAccessResult::Fault);
        }
        Ok(None)
    }

    pub fn read(&self, gpa: Gpa, data: &mut [u8]) -> BusAccessResult {
        match self.lookup(gpa, data.len()) {
            Ok(Some((entry, offset))) => entry.handler.mmio_read(offset, data),
            Ok(None) => BusAccessResult::Unmapped,
            Err(res) => res,
        }
    }

    pub fn write(&self, gpa: Gpa, data: &[u8]) -> BusAccessResult {
        match self.lookup(gpa, data.len()) {
            Ok(Some((entry, offset))) => entry.handler.mmio_write(offset, data),
            Ok(None) => BusAccessResult::Unmapped,
            Err(res) => res,
        }
    }
}

/// Immutable sorted, non-overlapping x86 I/O port interval table (`O(log N)` binary search).
#[derive(Clone, Default)]
pub struct IoPortRouter {
    entries: Vec<IoPortEntry>,
}

impl IoPortRouter {
    pub fn from_entries(mut entries: Vec<IoPortEntry>) -> Result<Self, VmmError> {
        for entry in &entries {
            if entry.size == 0 {
                return Err(VmmError::Device(format!(
                    "zero-sized I/O port registration at {:#x}",
                    entry.base
                )));
            }
            entry.end()?;
        }
        entries.sort_by_key(|e| e.base);
        for pair in entries.windows(2) {
            let prev_end = pair[0].end()?;
            if prev_end > u32::from(pair[1].base) {
                return Err(VmmError::Device(format!(
                    "overlapping I/O ports [{:#x}..{:#x}) and [{:#x}..{:#x})",
                    pair[0].base,
                    prev_end,
                    pair[1].base,
                    pair[1].end()?
                )));
            }
        }
        Ok(Self { entries })
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn entries(&self) -> &[IoPortEntry] {
        &self.entries
    }

    fn lookup(
        &self,
        port: u16,
        len: usize,
    ) -> Result<Option<(&IoPortEntry, u16)>, BusAccessResult> {
        let len_u32 = u32::try_from(len).map_err(|_| BusAccessResult::Fault)?;
        let port_u32 = u32::from(port);
        let access_end = port_u32
            .checked_add(len_u32)
            .ok_or(BusAccessResult::Fault)?;
        if access_end > 0x1_0000 {
            return Err(BusAccessResult::Fault);
        }
        let idx = self.entries.partition_point(|e| e.base <= port);
        if idx > 0 {
            let entry = &self.entries[idx - 1];
            let entry_end = u32::from(entry.base) + u32::from(entry.size);
            if port_u32 < entry_end {
                return if access_end <= entry_end {
                    Ok(Some((entry, port - entry.base)))
                } else {
                    Err(BusAccessResult::Fault)
                };
            }
        }
        if idx < self.entries.len() && access_end > u32::from(self.entries[idx].base) {
            return Err(BusAccessResult::Fault);
        }
        Ok(None)
    }

    pub fn read(&self, port: u16, data: &mut [u8]) -> BusAccessResult {
        match self.lookup(port, data.len()) {
            Ok(Some((entry, offset))) => entry.handler.io_read(offset, data),
            Ok(None) => BusAccessResult::Unmapped,
            Err(res) => res,
        }
    }

    pub fn write(&self, port: u16, data: &[u8]) -> BusAccessResult {
        match self.lookup(port, data.len()) {
            Ok(Some((entry, offset))) => entry.handler.io_write(offset, data),
            Ok(None) => BusAccessResult::Unmapped,
            Err(res) => res,
        }
    }
}

/// Immutable point-in-time routing table snapshot shared across all vCPU threads.
pub struct BusSnapshot {
    generation: u64,
    mmio: MmioRouter,
    io: IoPortRouter,
}

impl BusSnapshot {
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn mmio(&self) -> &MmioRouter {
        &self.mmio
    }

    pub fn io(&self) -> &IoPortRouter {
        &self.io
    }

    pub fn mmio_read(&self, gpa: Gpa, data: &mut [u8]) -> BusAccessResult {
        self.mmio.read(gpa, data)
    }

    pub fn mmio_write(&self, gpa: Gpa, data: &[u8]) -> BusAccessResult {
        self.mmio.write(gpa, data)
    }

    pub fn io_read(&self, port: u16, data: &mut [u8]) -> BusAccessResult {
        self.io.read(port, data)
    }

    pub fn io_write(&self, port: u16, data: &[u8]) -> BusAccessResult {
        self.io.write(port, data)
    }
}

/// Atomic bus routing edit operation applied inside [`DeviceBus::apply_batch`].
pub enum BusEdit {
    RemapMmio {
        id: BusRegionId,
        new_base: Gpa,
        new_size: u64,
    },
    UnregisterMmio(BusRegionId),
    RemapIo {
        id: BusRegionId,
        new_base: u16,
        new_size: u16,
    },
    UnregisterIo(BusRegionId),
}

mod batch;

/// Concurrent device bus using copy-on-write snapshot swaps for zero-lock hot-path dispatch.
pub struct DeviceBus {
    next_id: AtomicU64,
    writer_lock: Mutex<()>,
    snapshot: RwLock<Arc<BusSnapshot>>,
}

impl Default for DeviceBus {
    fn default() -> Self {
        Self::new()
    }
}

impl DeviceBus {
    pub fn new() -> Self {
        let initial = Arc::new(BusSnapshot {
            generation: 0,
            mmio: MmioRouter::default(),
            io: IoPortRouter::default(),
        });
        Self {
            next_id: AtomicU64::new(1),
            writer_lock: Mutex::new(()),
            snapshot: RwLock::new(initial),
        }
    }

    /// Loads the current immutable routing snapshot without holding any lock during dispatch.
    pub fn snapshot(&self) -> Result<Arc<BusSnapshot>, VmmError> {
        self.snapshot
            .read()
            .map(|guard| Arc::clone(&guard))
            .map_err(|_| VmmError::Device("device bus snapshot lock poisoned".into()))
    }

    pub fn generation(&self) -> Result<u64, VmmError> {
        Ok(self.snapshot()?.generation())
    }

    pub fn mmio_read(&self, gpa: Gpa, data: &mut [u8]) -> BusAccessResult {
        self.snapshot()
            .map_or(BusAccessResult::Fault, |s| s.mmio_read(gpa, data))
    }

    pub fn mmio_write(&self, gpa: Gpa, data: &[u8]) -> BusAccessResult {
        self.snapshot()
            .map_or(BusAccessResult::Fault, |s| s.mmio_write(gpa, data))
    }

    pub fn io_read(&self, port: u16, data: &mut [u8]) -> BusAccessResult {
        self.snapshot()
            .map_or(BusAccessResult::Fault, |s| s.io_read(port, data))
    }

    pub fn io_write(&self, port: u16, data: &[u8]) -> BusAccessResult {
        self.snapshot()
            .map_or(BusAccessResult::Fault, |s| s.io_write(port, data))
    }

    fn mutate<T>(
        &self,
        f: impl FnOnce(&mut Vec<MmioEntry>, &mut Vec<IoPortEntry>) -> Result<T, VmmError>,
    ) -> Result<(u64, T), VmmError> {
        let _writer_guard = self
            .writer_lock
            .lock()
            .map_err(|_| VmmError::Device("device bus writer lock poisoned".into()))?;
        let current = self.snapshot()?;
        let mut mmio_entries = current.mmio.entries.clone();
        let mut io_entries = current.io.entries.clone();
        let result = f(&mut mmio_entries, &mut io_entries)?;
        let next_gen = current.generation.saturating_add(1);
        let next = Arc::new(BusSnapshot {
            generation: next_gen,
            mmio: MmioRouter::from_entries(mmio_entries)?,
            io: IoPortRouter::from_entries(io_entries)?,
        });
        let mut slot = self
            .snapshot
            .write()
            .map_err(|_| VmmError::Device("device bus snapshot lock poisoned".into()))?;
        *slot = next;
        Ok((next_gen, result))
    }

    pub fn register_mmio(
        &self,
        base: Gpa,
        size: u64,
        handler: Arc<dyn MmioHandler>,
    ) -> Result<BusRegionId, VmmError> {
        let id = BusRegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.mutate(|mmio, _| {
            mmio.push(MmioEntry {
                id,
                base,
                size,
                handler,
            });
            Ok(id)
        })
        .map(|(_, id)| id)
    }

    pub fn register_io(
        &self,
        base: u16,
        size: u16,
        handler: Arc<dyn IoPortHandler>,
    ) -> Result<BusRegionId, VmmError> {
        let id = BusRegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.mutate(|_, io| {
            io.push(IoPortEntry {
                id,
                base,
                size,
                handler,
            });
            Ok(id)
        })
        .map(|(_, id)| id)
    }

    pub fn unregister_mmio(&self, id: BusRegionId) -> Result<(), VmmError> {
        self.apply_batch(&[BusEdit::UnregisterMmio(id)]).map(|_| ())
    }

    pub fn remap_mmio(
        &self,
        id: BusRegionId,
        new_base: Gpa,
        new_size: u64,
    ) -> Result<(), VmmError> {
        self.apply_batch(&[BusEdit::RemapMmio {
            id,
            new_base,
            new_size,
        }])
        .map(|_| ())
    }

    pub fn unregister_io(&self, id: BusRegionId) -> Result<(), VmmError> {
        self.apply_batch(&[BusEdit::UnregisterIo(id)]).map(|_| ())
    }

    pub fn remap_io(&self, id: BusRegionId, new_base: u16, new_size: u16) -> Result<(), VmmError> {
        self.apply_batch(&[BusEdit::RemapIo {
            id,
            new_base,
            new_size,
        }])
        .map(|_| ())
    }
}
