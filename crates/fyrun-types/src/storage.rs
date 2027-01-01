//! OS-agnostic block storage (sync + async scatter-gather) and audio contracts (`contracts-v1.2`).

use serde::{Deserialize, Serialize};

use crate::{NotifierHandle, VmmError};

/// Supported native virtual disk formats (zero `qemu-img` dependency).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiskFormat {
    RawSparse,
    Qcow2V3,
}

/// Capability and geometry metadata of a block device backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockCaps {
    pub format: DiskFormat,
    pub capacity_bytes: u64,
    pub sector_size: u32,
    pub read_only: bool,
    pub supports_trim: bool,
    pub supports_flush: bool,
}

impl BlockCaps {
    pub fn validate(&self) -> Result<(), VmmError> {
        if self.sector_size < 512 || !self.sector_size.is_power_of_two() {
            return Err(VmmError::Storage(format!(
                "invalid sector_size {}",
                self.sector_size
            )));
        }
        if self.capacity_bytes == 0
            || !self
                .capacity_bytes
                .is_multiple_of(u64::from(self.sector_size))
        {
            return Err(VmmError::Storage(format!(
                "capacity {} must be a non-zero multiple of sector_size {}",
                self.capacity_bytes, self.sector_size
            )));
        }
        Ok(())
    }
}

/// Persistent identity and metadata for one file layer of a disk image.
///
/// Threat model: snapshot disk binding protects against accidental misuse
/// (reusing a stale snapshot after writes, swapping a disk file, or modifying a
/// backing layer) and software bugs. It is NOT designed to defend against
/// deliberate timestamp spoofing by a host attacker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskLayerBinding {
    pub format: DiskFormat,
    pub file_identity: (u64, u64),
    pub physical_bytes: u64,
    pub modified_secs: i64,
    pub modified_nanos: u32,
}

/// Synchronous block backend for unit tests and lightweight direct paths.
pub trait BlockBackend: Send + Sync {
    fn caps(&self) -> BlockCaps;
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), VmmError>;
    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<(), VmmError>;
    fn flush(&self) -> Result<(), VmmError>;
    fn discard(&self, offset: u64, len: u64) -> Result<(), VmmError>;

    /// Returns ordered file-layer bindings (top layer first, then full backing
    /// chain) for writable-disk snapshot binding. Returning `Ok(None)` marks a
    /// backend that cannot reliably bind snapshots (such as a physical drive or
    /// custom backend); snapshot save and restore reject writable disks that
    /// return `Ok(None)`.
    fn snapshot_binding(&self) -> Result<Option<Vec<DiskLayerBinding>>, VmmError> {
        Ok(None)
    }

    /// Advances the on-disk modification timestamp once before a VM or
    /// maintenance tool begins mutating this writable image. Skipped on
    /// read-only backends and physical drives.
    fn bump_modified_before_run(&self) -> Result<(), VmmError> {
        Ok(())
    }
}

/// Caller-assigned identifier correlating an async block submission with its completion.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BlockRequestId(pub u64);

/// Asynchronous block operation kind (supports NVMe FUA, flush barriers, and sparse TRIM).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlockOp {
    Read,
    Write { fua: bool },
    Flush,
    Discard,
}

/// One host virtual-memory scatter-gather buffer segment for multi-page PRP / VirtIO I/O.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockSegment {
    pub host_ptr: usize,
    pub len: usize,
}

/// One queued asynchronous scatter-gather block I/O submission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockRequest {
    pub id: BlockRequestId,
    /// Submission/completion queue selector for multi-queue NVMe demultiplexing.
    pub queue_id: u16,
    pub op: BlockOp,
    pub offset: u64,
    /// Total logical byte length (for `Discard`, `segments` is empty and `len` is discarded bytes).
    pub len: u64,
    /// Pinned host memory segments for `Read`/`Write` (empty for `Flush`/`Discard`).
    pub segments: Vec<BlockSegment>,
}

/// Outcome of one completed asynchronous block request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockCompletion {
    pub id: BlockRequestId,
    pub queue_id: u16,
    pub status: Result<usize, VmmError>,
}

/// Asynchronous submission/completion block engine backing NVMe 1.4 and VirtIO-blk (IOCP / `io_uring`).
pub trait AsyncBlockBackend: Send + Sync {
    fn caps(&self) -> BlockCaps;

    /// Optionally binds an OS event/eventfd signaled when new completions become ready.
    fn set_completion_notifier(&self, notifier: Option<NotifierHandle>) -> Result<(), VmmError>;

    /// Submits an asynchronous scatter-gather block request.
    ///
    /// # Safety
    /// For `Read` and `Write`, every [`BlockSegment`] in `req.segments` must point to pinned,
    /// valid host memory (writable for `Read`, readable for `Write`) that remains mapped until
    /// either the matching [`BlockCompletion`] is observed via `poll_completions` or `drain()`
    /// returns `Ok(())`.
    unsafe fn submit(&self, req: BlockRequest) -> Result<(), VmmError>;

    fn poll_completions(&self, out: &mut Vec<BlockCompletion>) -> Result<usize, VmmError>;

    /// Waits for all in-flight operations and persists pending metadata barriers (reset/quiesce).
    fn drain(&self) -> Result<(), VmmError>;
}

/// Direction of an audio stream (independent Output and Input devices).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioDirection {
    Output,
    Input,
}

/// PCM stream parameters negotiated by `virtio-sound-pci`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioFormat {
    pub sample_rate_hz: u32,
    pub channels: u8,
    pub bits_per_sample: u8,
}

/// OS-agnostic audio stream backend implemented over WASAPI (Windows) and PipeWire (Linux).
pub trait AudioBackend: Send + Sync {
    fn direction(&self) -> AudioDirection;
    fn open_stream(&self, format: AudioFormat) -> Result<(), VmmError>;
    fn write_frames(&self, pcm_bytes: &[u8]) -> Result<usize, VmmError>;
    fn read_frames(&self, pcm_bytes: &mut [u8]) -> Result<usize, VmmError>;
    fn close_stream(&self) -> Result<(), VmmError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_caps_rejects_unaligned_capacity() {
        let ok = BlockCaps {
            format: DiskFormat::Qcow2V3,
            capacity_bytes: 4096 * 1024,
            sector_size: 4096,
            read_only: false,
            supports_trim: true,
            supports_flush: true,
        };
        assert!(ok.validate().is_ok());

        let bad = BlockCaps {
            capacity_bytes: 4097,
            ..ok
        };
        assert!(bad.validate().is_err());
    }
}
