//! Shared mock fixtures for `vmm-core` integration tests.
#![allow(dead_code)]

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use vmm_contracts::{
    BusAccessResult, GuestArch, HostRegionKind, IoPortHandler, MmioHandler, VmStateCodec, VmmError,
};
use vmm_core::control::{
    CONTROL_PROTOCOL_VERSION, ControlError, ControlHandler, DisplayInfoSnapshot, PortForwardInfo,
    StatusSnapshot, VmInfoSnapshot,
};
use vmm_core::memory::{AlignedBacking, MemoryBacking};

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

pub struct MockControl {
    pub acpi: AtomicUsize,
    pub force: AtomicUsize,
    pub reboots: AtomicUsize,
    pub paused: AtomicBool,
    pub serial: Mutex<Vec<u8>>,
    pub last_snapshot: Mutex<Option<String>>,
}

impl MockControl {
    pub fn new() -> Self {
        Self {
            acpi: AtomicUsize::new(0),
            force: AtomicUsize::new(0),
            reboots: AtomicUsize::new(0),
            paused: AtomicBool::new(false),
            serial: Mutex::new(Vec::new()),
            last_snapshot: Mutex::new(None),
        }
    }
}

impl ControlHandler for MockControl {
    fn status(&self) -> StatusSnapshot {
        StatusSnapshot {
            state: if self.paused.load(Ordering::SeqCst) {
                "paused".into()
            } else {
                "running".into()
            },
            cpus: 8,
            memory_mib: 4096,
            elapsed_ms: 1234,
            vm_exits: 42_000,
            forwards: self.forwards(),
        }
    }

    fn info(&self) -> VmInfoSnapshot {
        VmInfoSnapshot {
            protocol: CONTROL_PROTOCOL_VERSION,
            version: "0.1.0".into(),
            arch: GuestArch::X86_64,
            cpus: 8,
            memory_mib: 4096,
            pid: 9999,
        }
    }

    fn forwards(&self) -> Vec<PortForwardInfo> {
        vec![PortForwardInfo::tcp(50022, 22)]
    }

    fn shutdown_acpi(&self) -> Result<(), ControlError> {
        self.acpi.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn shutdown_force(&self) -> Result<(), ControlError> {
        self.force.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn reboot(&self) -> Result<(), ControlError> {
        self.reboots.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn serial_write(&self, data: &[u8]) -> Result<(), ControlError> {
        self.serial.lock().expect("lock").extend_from_slice(data);
        Ok(())
    }

    fn vm_pause(&self) -> Result<(), ControlError> {
        self.paused.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn vm_resume(&self) -> Result<(), ControlError> {
        self.paused.store(false, Ordering::SeqCst);
        Ok(())
    }

    fn vm_snapshot_save(&self, path: &str) -> Result<u64, ControlError> {
        *self.last_snapshot.lock().expect("lock") = Some(path.to_owned());
        Ok(4096)
    }

    fn display_info(&self) -> Option<DisplayInfoSnapshot> {
        Some(DisplayInfoSnapshot {
            width: 1920,
            height: 1080,
            active: true,
            frame_count: 60,
        })
    }
}
