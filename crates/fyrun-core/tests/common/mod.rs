//! Shared mock fixtures for `fyrun-core` integration tests.
#![allow(dead_code)]

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use fyrun_memory::{AlignedBacking, MemoryBacking};
use fyrun_types::{
    BusAccessResult, HostRegionKind, IoPortHandler, MmioHandler, VmStateCodec, VmmError,
};

pub struct PatternMmio {
    pub tag: u32,
    pub writes: AtomicU64,
}

impl PatternMmio {
    pub fn new(tag: u32) -> Self {
        Self {
            tag,
            writes: AtomicU64::new(0),
        }
    }
}

impl MmioHandler for PatternMmio {
    fn mmio_read(&self, offset: u64, data: &mut [u8]) -> BusAccessResult {
        if data.len() != 4 {
            return BusAccessResult::Fault;
        }
        let encoded = (self.tag << 16) | ((offset as u32) & 0xFFFF);
        data.copy_from_slice(&encoded.to_le_bytes());
        BusAccessResult::Handled
    }

    fn mmio_write(&self, _offset: u64, _data: &[u8]) -> BusAccessResult {
        self.writes.fetch_add(1, Ordering::Relaxed);
        BusAccessResult::Handled
    }
}

pub struct PatternIo {
    pub tag: u16,
    pub writes: AtomicU64,
}

impl IoPortHandler for PatternIo {
    fn io_read(&self, offset: u16, data: &mut [u8]) -> BusAccessResult {
        if data.len() != 2 {
            return BusAccessResult::Fault;
        }
        let val = self.tag.wrapping_add(offset);
        data.copy_from_slice(&val.to_le_bytes());
        BusAccessResult::Handled
    }

    fn io_write(&self, _offset: u16, _data: &[u8]) -> BusAccessResult {
        self.writes.fetch_add(1, Ordering::Relaxed);
        BusAccessResult::Handled
    }
}

pub struct TrackedBacking {
    pub inner: AlignedBacking,
    pub drops: Arc<AtomicUsize>,
}

// SAFETY: `TrackedBacking` delegates to `AlignedBacking` which upholds `MemoryBacking` invariants.
unsafe impl MemoryBacking for TrackedBacking {
    fn as_ptr(&self) -> *mut u8 {
        self.inner.as_ptr()
    }

    fn len(&self) -> usize {
        self.inner.len()
    }

    fn host_region_kind(&self) -> HostRegionKind {
        HostRegionKind::Anonymous
    }
}

impl Drop for TrackedBacking {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::SeqCst);
    }
}

pub struct MockCodec {
    pub kind: &'static str,
    pub id: String,
    pub version: u32,
    pub payload: Mutex<Vec<u8>>,
    pub restored_version: AtomicU32,
    pub quiesced: AtomicBool,
    pub quiesce_calls: AtomicUsize,
    pub resume_calls: AtomicUsize,
    pub refuse_save: AtomicBool,
    pub fail_quiesce: AtomicBool,
    pub fail_load: AtomicBool,
    pub panic_load: AtomicBool,
}

impl MockCodec {
    pub fn new(kind: &'static str, id: &str, version: u32, payload: &[u8]) -> Self {
        Self {
            kind,
            id: id.to_owned(),
            version,
            payload: Mutex::new(payload.to_vec()),
            restored_version: AtomicU32::new(0),
            quiesced: AtomicBool::new(false),
            quiesce_calls: AtomicUsize::new(0),
            resume_calls: AtomicUsize::new(0),
            refuse_save: AtomicBool::new(false),
            fail_quiesce: AtomicBool::new(false),
            fail_load: AtomicBool::new(false),
            panic_load: AtomicBool::new(false),
        }
    }
}

impl VmStateCodec for MockCodec {
    fn device_kind(&self) -> &'static str {
        self.kind
    }

    fn instance_id(&self) -> String {
        self.id.clone()
    }

    fn state_version(&self) -> u32 {
        self.version
    }

    fn check_save_ready(&self) -> Result<(), VmmError> {
        if self.refuse_save.load(Ordering::SeqCst) {
            return Err(VmmError::VmState(format!("{} refused save", self.id)));
        }
        Ok(())
    }

    fn quiesce(&self) -> Result<(), VmmError> {
        if self.fail_quiesce.load(Ordering::SeqCst) {
            return Err(VmmError::VmState(format!("{} quiesce failed", self.id)));
        }
        self.quiesce_calls.fetch_add(1, Ordering::SeqCst);
        self.quiesced.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn resume(&self) -> Result<(), VmmError> {
        self.resume_calls.fetch_add(1, Ordering::SeqCst);
        self.quiesced.store(false, Ordering::SeqCst);
        Ok(())
    }

    fn save_to(&self, writer: &mut dyn Write) -> Result<(), VmmError> {
        let data = self.payload.lock().expect("lock").clone();
        writer
            .write_all(&data)
            .map_err(|e| VmmError::VmState(e.to_string()))
    }

    fn load_from(&self, state_version: u32, reader: &mut dyn Read) -> Result<(), VmmError> {
        if self.panic_load.load(Ordering::SeqCst) {
            panic!("{} load_from simulated panic", self.id);
        }
        if self.fail_load.load(Ordering::SeqCst) {
            return Err(VmmError::VmState(format!("{} load_from failed", self.id)));
        }
        let mut buf = Vec::new();
        reader
            .read_to_end(&mut buf)
            .map_err(|e| VmmError::VmState(e.to_string()))?;
        *self.payload.lock().expect("lock") = buf;
        self.restored_version.store(state_version, Ordering::SeqCst);
        Ok(())
    }
}
