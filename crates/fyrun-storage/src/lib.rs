//! Native RAW and QCOW2 storage and asynchronous guest scatter/gather I/O.
#![deny(unsafe_code)]

mod async_io;
mod inflate;
mod memory_image;
pub use memory_image::MemoryImageBackend;
#[allow(unsafe_code)] // OS event handles and eventfd duplication.
mod notifier;
mod qcow2;
pub use qcow2::img as qcow2_img;
pub use qcow2::snap::Qcow2SnapshotInfo;
#[allow(unsafe_code)] // Native file handles and sparse file operations.
mod raw;
pub mod vmdk;

pub use async_io::{AsyncBlockEngine, AsyncBlockSource, AsyncIoDriverKind, AsyncReadBlockEngine};
pub use qcow2::img::{
    ImageInfo, Qcow2CheckReport, convert_qcow2_to_raw, convert_raw_to_qcow2, create_qcow2,
    inspect_image,
};
pub use qcow2::{BackingPolicy, Qcow2Backend, Qcow2Backend as Qcow2ImageBackend, Qcow2ReadBackend};
pub use raw::{ImageLock, RawImageBackend};

use fyrun_types::VmmError;
pub use fyrun_types::{
    AsyncBlockBackend, BlockBackend, BlockCaps, BlockCompletion, BlockOp, BlockRequest,
    BlockRequestId, BlockSegment, DiskFormat,
};

fn image_caps(
    format: DiskFormat,
    capacity_bytes: u64,
    sector_size: u32,
    writable: bool,
) -> Result<BlockCaps, VmmError> {
    let caps = BlockCaps {
        format,
        capacity_bytes,
        sector_size,
        read_only: !writable,
        supports_trim: writable,
        supports_flush: true,
    };
    caps.validate()?;
    Ok(caps)
}

fn check_range(caps: BlockCaps, offset: u64, len: u64) -> Result<(), VmmError> {
    let sector = u64::from(caps.sector_size);
    if !offset.is_multiple_of(sector) || !len.is_multiple_of(sector) {
        return Err(VmmError::Storage("unaligned block I/O".into()));
    }
    if offset
        .checked_add(len)
        .is_none_or(|end| end > caps.capacity_bytes)
    {
        return Err(VmmError::Storage("block I/O outside disk capacity".into()));
    }
    Ok(())
}

fn read_only() -> VmmError {
    VmmError::Storage("read-only backend".into())
}

/// Validates sector-aligned virtual disk capacity.
pub fn validate_disk_size(bytes: u64) -> Result<(), VmmError> {
    if bytes == 0 || !bytes.is_multiple_of(512) {
        return Err(VmmError::Storage(format!(
            "disk size {bytes} must be a non-zero multiple of 512"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_size_requires_sector_alignment() {
        assert!(validate_disk_size(4096).is_ok());
        assert!(validate_disk_size(0).is_err());
        assert!(validate_disk_size(513).is_err());
    }
}
