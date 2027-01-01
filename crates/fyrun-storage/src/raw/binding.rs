//! Lifecycle-level disk layer binding metadata and mtime advancement.
//!
//! Threat model: snapshot disk binding protects against accidental misuse
//! (reusing a stale snapshot after writes, swapping a disk file, or modifying a
//! backing layer) and software bugs. It is NOT designed to defend against
//! deliberate timestamp spoofing by a host attacker.
//!
//! Unlike per-write hooks, `ensure_mtime_bumped` runs only at lifecycle
//! boundaries (before vCPU launch/resume and before mutating maintenance
//! commands), leaving steady-state read/write paths identical to `main`.

use super::io_error;
use crate::{DiskFormat, VmmError};
use fyrun_types::DiskLayerBinding;
use std::{
    fs::File,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

fn system_time_parts(t: SystemTime) -> (i64, u32) {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
        Err(e) => {
            let d = e.duration();
            if d.subsec_nanos() == 0 {
                (-(d.as_secs() as i64), 0)
            } else {
                (-(d.as_secs() as i64) - 1, 1_000_000_000 - d.subsec_nanos())
            }
        }
    }
}

#[cfg(windows)]
fn set_modified_time(primary: &File, time: SystemTime) -> Result<(), VmmError> {
    use std::{
        io,
        os::windows::io::{AsRawHandle, FromRawHandle, RawHandle},
        ptr,
    };

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn ReOpenFile(file: RawHandle, access: u32, share: u32, flags: u32) -> RawHandle;
        fn SetFileTime(
            file: RawHandle,
            creation: *const FileTime,
            last_access: *const FileTime,
            last_write: *const FileTime,
        ) -> i32;
    }

    const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
    const FILE_SHARE_ALL: u32 = 7;
    const EPOCH_DIFF_SECS: i128 = 11_644_473_600;
    let (secs, nanos) = system_time_parts(time);
    let ticks = (i128::from(secs) + EPOCH_DIFF_SECS)
        .checked_mul(10_000_000)
        .and_then(|v| v.checked_add(i128::from(nanos) / 100))
        .ok_or_else(|| VmmError::Storage("FILETIME overflow".into()))?;
    let ticks = u64::try_from(ticks)
        .map_err(|_| VmmError::Storage("FILETIME before Windows epoch".into()))?;
    let ft = FileTime {
        low: ticks as u32,
        high: (ticks >> 32) as u32,
    };
    // SAFETY: borrowed primary handle stays live; a distinct short-lived
    // FILE_WRITE_ATTRIBUTES handle avoids disabling auto-mtime updates on `primary`.
    let h = unsafe {
        ReOpenFile(
            primary.as_raw_handle(),
            FILE_WRITE_ATTRIBUTES,
            FILE_SHARE_ALL,
            0,
        )
    };
    if h.is_null() || h as isize == -1 {
        return Err(io_error(io::Error::last_os_error()));
    }
    // SAFETY: ReOpenFile returned a new owned handle transferred once to `attr`.
    let attr = unsafe { File::from_raw_handle(h) };
    // SAFETY: live attribute handle and initialized FILETIME struct.
    if unsafe { SetFileTime(attr.as_raw_handle(), ptr::null(), ptr::null(), &ft) } == 0 {
        return Err(io_error(io::Error::last_os_error()));
    }
    Ok(())
}

#[cfg(not(windows))]
fn set_modified_time(file: &File, time: SystemTime) -> Result<(), VmmError> {
    file.set_modified(time).map_err(io_error)
}

/// Advances the file's last-modified timestamp strictly past its prior value
/// and syncs metadata to durable storage before the guest or maintenance tool
/// begins modifying the image.
pub(crate) fn ensure_mtime_bumped(file: &File) -> Result<(), VmmError> {
    let old = file
        .metadata()
        .map_err(io_error)?
        .modified()
        .map_err(io_error)?;
    let now = SystemTime::now();
    let steps = [
        Duration::from_nanos(100),
        Duration::from_millis(1),
        Duration::from_millis(10),
        Duration::from_millis(100),
        Duration::from_secs(1),
        Duration::from_secs(2),
    ];
    for (idx, step) in steps.iter().enumerate() {
        let bumped = old
            .checked_add(*step)
            .ok_or_else(|| VmmError::Storage("image modification time overflow".into()))?;
        let candidate = if idx == 0 { now.max(bumped) } else { bumped };
        set_modified_time(file, candidate)?;
        let observed = file
            .metadata()
            .map_err(io_error)?
            .modified()
            .map_err(io_error)?;
        if observed > old {
            file.sync_all().map_err(io_error)?;
            return Ok(());
        }
    }
    Err(VmmError::Storage(
        "failed to advance image modification time strictly past prior value".into(),
    ))
}

pub(crate) fn layer_binding(file: &File, format: DiskFormat) -> Result<DiskLayerBinding, VmmError> {
    let file_identity = fyrun_host::fs_ops::handle_identity(file)?;
    let meta = file.metadata().map_err(io_error)?;
    let modified = meta.modified().map_err(io_error)?;
    let (modified_secs, modified_nanos) = system_time_parts(modified);
    Ok(DiskLayerBinding {
        format,
        file_identity,
        physical_bytes: meta.len(),
        modified_secs,
        modified_nanos,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BlockBackend, RawImageBackend};

    #[test]
    fn lifecycle_mtime_bump_advances_strictly_and_preserves_auto_updates() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("fyrun-v2-mtime-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("disk.raw");
        let backend = RawImageBackend::create_sparse(&path, 8192, 512).unwrap();
        let t0 = std::fs::metadata(&path).unwrap().modified().unwrap();

        backend.bump_modified_before_run().unwrap();
        let t1 = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert!(t1 > t0, "expected t1 ({t1:?}) > t0 ({t0:?})");

        std::thread::sleep(Duration::from_millis(40));
        backend.write_at(0, &[0x11; 512]).unwrap();
        let t2 = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert!(
            t2 > t1,
            "expected subsequent write to auto-update mtime: t2 ({t2:?}) <= t1 ({t1:?})"
        );

        drop(backend);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
