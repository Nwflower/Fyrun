//! Deterministic Q35 oracle fixtures: freezable virtual clock and in-memory device backends.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use fyrun_devices::PciSlot;
use fyrun_devices::pc::VirtualClock;
use fyrun_devices::pc::routing::slot_gsi;
use fyrun_devices::virtio::{NetBackend, SendOutcome};
use fyrun_machine_x86::Machine;
use fyrun_types::{
    AudioBackend, AudioDirection, AudioFormat, BlockBackend, BlockCaps, DiskFormat, VmmError,
};

use super::q35_diff::{Q35StorageBench, Q35StorageConfig, run_q35_storage_bench};

/// Virtual clock that tracks real elapsed time until frozen for byte-exact snapshot checks.
pub struct OracleClock {
    start: Instant,
    frozen: AtomicBool,
    frozen_ns: AtomicU64,
}

impl OracleClock {
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
            frozen: AtomicBool::new(false),
            frozen_ns: AtomicU64::new(0),
        }
    }

    /// Pins `now_ns` to the current reading so save/restore snapshots stay byte-identical.
    pub fn freeze(&self) {
        let now = self.start.elapsed().as_nanos() as u64;
        self.frozen_ns.store(now, Ordering::Release);
        self.frozen.store(true, Ordering::Release);
    }

    pub fn thaw(&self) {
        self.frozen.store(false, Ordering::Release);
    }
}

impl Default for OracleClock {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtualClock for OracleClock {
    fn now_ns(&self) -> u64 {
        if self.frozen.load(Ordering::Acquire) {
            self.frozen_ns.load(Ordering::Acquire)
        } else {
            self.start.elapsed().as_nanos() as u64
        }
    }
}

struct MemDisk {
    size: u64,
    data: Mutex<Vec<u8>>,
    write_gen: std::sync::atomic::AtomicU64,
}

impl MemDisk {
    fn new(size: usize) -> Self {
        Self {
            size: size as u64,
            data: Mutex::new(vec![0; size]),
            write_gen: std::sync::atomic::AtomicU64::new(0),
        }
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Vec<u8>>, VmmError> {
        self.data
            .lock()
            .map_err(|_| VmmError::Device("q35 mem disk lock poisoned".into()))
    }
}

impl BlockBackend for MemDisk {
    fn caps(&self) -> BlockCaps {
        BlockCaps {
            format: DiskFormat::RawSparse,
            capacity_bytes: self.size,
            sector_size: 512,
            read_only: false,
            supports_flush: true,
            supports_trim: false,
        }
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), VmmError> {
        let start = usize::try_from(offset)
            .map_err(|_| VmmError::Storage("q35 mem disk offset overflow".into()))?;
        let end = start
            .checked_add(buf.len())
            .ok_or_else(|| VmmError::Storage("q35 mem disk read overflow".into()))?;
        let data = self.lock()?;
        let src = data
            .get(start..end)
            .ok_or_else(|| VmmError::Storage("q35 mem disk read out of range".into()))?;
        buf.copy_from_slice(src);
        Ok(())
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<(), VmmError> {
        let start = usize::try_from(offset)
            .map_err(|_| VmmError::Storage("q35 mem disk offset overflow".into()))?;
        let end = start
            .checked_add(buf.len())
            .ok_or_else(|| VmmError::Storage("q35 mem disk write overflow".into()))?;
        let mut data = self.lock()?;
        let dst = data
            .get_mut(start..end)
            .ok_or_else(|| VmmError::Storage("q35 mem disk write out of range".into()))?;
        dst.copy_from_slice(buf);
        self.write_gen
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    fn flush(&self) -> Result<(), VmmError> {
        Ok(())
    }

    fn discard(&self, _: u64, _: u64) -> Result<(), VmmError> {
        Err(VmmError::Unsupported("q35 mem disk discard"))
    }

    fn snapshot_binding(&self) -> Result<Option<Vec<fyrun_types::DiskLayerBinding>>, VmmError> {
        Ok(Some(vec![fyrun_types::DiskLayerBinding {
            format: DiskFormat::RawSparse,
            file_identity: (u64::MAX, 0),
            physical_bytes: self.size,
            modified_secs: self.write_gen.load(std::sync::atomic::Ordering::Acquire) as i64,
            modified_nanos: 0,
        }]))
    }
}

struct NullNet;

impl NetBackend for NullNet {
    fn send(&self, _: &[u8]) -> Result<SendOutcome, VmmError> {
        Ok(SendOutcome::Sent)
    }

    fn receive(&self) -> Result<Option<Vec<u8>>, VmmError> {
        Ok(None)
    }

    fn link_up(&self) -> Result<bool, VmmError> {
        Ok(false)
    }

    fn set_mac(&self, _: [u8; 6]) -> Result<(), VmmError> {
        Ok(())
    }
}

struct NullAudio(AudioDirection);

impl AudioBackend for NullAudio {
    fn direction(&self) -> AudioDirection {
        self.0
    }

    fn open_stream(&self, _: AudioFormat) -> Result<(), VmmError> {
        Ok(())
    }

    fn write_frames(&self, _: &[u8]) -> Result<usize, VmmError> {
        Ok(0)
    }

    fn read_frames(&self, _: &mut [u8]) -> Result<usize, VmmError> {
        Ok(0)
    }

    fn close_stream(&self) -> Result<(), VmmError> {
        Ok(())
    }
}

/// Attaches the six Q35 PCIe endpoints with bounded in-memory backends.
pub fn attach_phase2_devices(machine: &mut Machine) -> Result<(), VmmError> {
    let nvme_gsi = slot_gsi(PciSlot::NvmeSystem, 0)?;
    machine.attach_nvme(
        PciSlot::NvmeSystem,
        std::sync::Arc::new(MemDisk::new(8 << 20)),
        nvme_gsi,
    )?;
    machine.attach_xhci()?;
    machine.attach_virtio_net(std::sync::Arc::new(NullNet), [2, 0, 0, 0, 0, 1])?;
    machine.attach_virtio_blk(
        std::sync::Arc::new(MemDisk::new(8 << 20)),
        *b"FyRun-q35x-000000001",
    )?;
    machine.attach_virtio_sound(std::sync::Arc::new(NullAudio(AudioDirection::Output)))?;
    machine.attach_virtio_sound(std::sync::Arc::new(NullAudio(AudioDirection::Input)))?;
    Ok(())
}

pub(super) struct XorShift64(u64);

impl XorShift64 {
    pub(super) fn new(seed: u64) -> Self {
        Self(if seed == 0 {
            0x9e37_79b9_7f4a_7c15
        } else {
            seed
        })
    }

    pub(super) fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

pub(super) fn fill_block(buf: &mut [u8], tag: u64) {
    let mut rng = XorShift64::new(tag ^ 0xa5a5_5a5a_1234_5678);
    for chunk in buf.chunks_mut(8) {
        let word = rng.next().to_le_bytes();
        chunk.copy_from_slice(&word[..chunk.len()]);
    }
}

/// Exclusively created temporary directory; Drop removes only the directory it created.
pub struct OwnedTempDir {
    path: PathBuf,
}

impl OwnedTempDir {
    /// Atomically creates `prefix_<pid>_<attempt>` under `parent`, retrying collisions.
    pub fn create(parent: &Path, prefix: &str) -> Result<Self, VmmError> {
        fs::create_dir_all(parent)
            .map_err(|e| VmmError::Storage(format!("create {}: {e}", parent.display())))?;
        let pid = std::process::id();
        for attempt in 0..1024u32 {
            let path = parent.join(format!("{prefix}_{pid}_{attempt}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(VmmError::Storage(format!(
                        "create_dir {}: {e}",
                        path.display()
                    )));
                }
            }
        }
        Err(VmmError::Storage(format!(
            "unable to allocate temp dir {prefix} under {}",
            parent.display()
        )))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for OwnedTempDir {
    fn drop(&mut self) {
        match fs::remove_dir_all(&self.path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => eprintln!("q35 oracle temp dir cleanup {}: {e}", self.path.display()),
        }
    }
}

/// Runs the 4K micro-oracle in an owned temp dir; reopens RAW/QCOW2 after Flush to verify persistence.
pub fn run_q35_storage_suite(
    scratch_dir: &Path,
    cfg: &Q35StorageConfig,
) -> Result<Vec<Q35StorageBench>, VmmError> {
    let owned = OwnedTempDir::create(scratch_dir, "q35_storage")?;
    let raw_path = owned.path().join("image.raw");
    let qcow_path = owned.path().join("image.qcow2");
    let raw = run_q35_storage_bench(
        &mut || {
            Ok(Box::new(fyrun_storage::RawImageBackend::create_sparse(
                &raw_path,
                cfg.image_size_bytes,
                512,
            )?))
        },
        &mut || {
            Ok(Box::new(fyrun_storage::RawImageBackend::open_read_only(
                &raw_path, 512,
            )?))
        },
        "raw",
        cfg,
    )?;
    fyrun_storage::create_qcow2(&qcow_path, cfg.image_size_bytes, 16, None)?;
    let qcow2 = run_q35_storage_bench(
        &mut || {
            Ok(Box::new(fyrun_storage::Qcow2Backend::open_read_write(
                &qcow_path,
            )?))
        },
        &mut || {
            Ok(Box::new(fyrun_storage::Qcow2Backend::open_read_only(
                &qcow_path,
            )?))
        },
        "qcow2",
        cfg,
    )?;
    drop(owned);
    Ok(vec![raw, qcow2])
}
