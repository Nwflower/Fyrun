//! File identity across aliases and same-volume publication of staged files.
use fyrun_types::VmmError;
use std::{io, path::Path};

/// Returns the volume/device and file index/inode for an already-open file handle.
#[cfg(windows)]
pub fn handle_identity(file: &std::fs::File) -> Result<(u64, u64), VmmError> {
    use std::mem::MaybeUninit;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut info = MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::zeroed();
    // SAFETY: `file` is open and valid; `info` points to writable storage.
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) };
    if ok == 0 {
        return Err(VmmError::Device(format!(
            "inspect open disk identity: {}",
            io::Error::last_os_error()
        )));
    }
    // SAFETY: `GetFileInformationByHandle` succeeded and initialized `info`.
    let info = unsafe { info.assume_init() };
    let idx = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    Ok((u64::from(info.dwVolumeSerialNumber), idx))
}

#[cfg(unix)]
pub fn handle_identity(file: &std::fs::File) -> Result<(u64, u64), VmmError> {
    use std::os::unix::fs::MetadataExt;
    let meta = file
        .metadata()
        .map_err(|e| VmmError::Device(format!("stat open disk: {e}")))?;
    Ok((meta.dev(), meta.ino()))
}

#[cfg(not(any(windows, unix)))]
pub fn handle_identity(_file: &std::fs::File) -> Result<(u64, u64), VmmError> {
    Err(VmmError::Unsupported("disk identity check"))
}

/// Returns the volume/device and file index/inode, following links.
#[cfg(windows)]
pub fn file_identity(path: &Path) -> Result<(u64, u64), VmmError> {
    let file = std::fs::File::open(path)
        .map_err(|e| VmmError::Device(format!("open disk {}: {e}", path.display())))?;
    handle_identity(&file)
}

#[cfg(unix)]
pub fn file_identity(path: &Path) -> Result<(u64, u64), VmmError> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path)
        .map_err(|e| VmmError::Device(format!("stat disk {}: {e}", path.display())))?;
    Ok((meta.dev(), meta.ino()))
}

#[cfg(not(any(windows, unix)))]
pub fn file_identity(_path: &Path) -> Result<(u64, u64), VmmError> {
    Err(VmmError::Unsupported("disk identity check"))
}

/// Publish a staged file on the destination volume without a check-then-rename race.
#[cfg(all(windows, target_arch = "x86_64"))]
pub fn atomic_publish(tmp: &Path, dst: &Path, overwrite: bool) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MoveFileExW};
    let tw = crate::win32::wide(tmp.as_os_str())?;
    let dw = crate::win32::wide(dst.as_os_str())?;
    let flags = MOVEFILE_REPLACE_EXISTING * u32::from(overwrite);
    // SAFETY: `tw` and `dw` are NUL-terminated UTF-16 buffers that outlive the `MoveFileExW` call.
    // Both paths share the same parent directory, so rename is same-volume and atomic.
    let rc = unsafe { MoveFileExW(tw.as_ptr(), dw.as_ptr(), flags) };
    (rc != 0).then_some(()).ok_or_else(io::Error::last_os_error)
}
#[cfg(not(all(windows, target_arch = "x86_64")))]
pub fn atomic_publish(tmp: &Path, dst: &Path, overwrite: bool) -> io::Result<()> {
    use std::fs;
    if overwrite {
        return fs::rename(tmp, dst);
    }
    fs::hard_link(tmp, dst)?;
    if let Err(e) = fs::remove_file(tmp) {
        eprintln!("FAIL img unlink staged {}: {e}", tmp.display());
    }
    Ok(())
}
