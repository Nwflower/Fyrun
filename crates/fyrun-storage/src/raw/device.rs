//! Device capacity is queried on the open handle, never inferred from st_size.
use super::*;

pub(crate) fn device_path(path: &Path) -> bool {
    #[cfg(windows)]
    {
        let name = path.as_os_str().to_string_lossy().to_ascii_lowercase();
        name.strip_prefix(r"\\.\physicaldrive")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::FileTypeExt;
        path.metadata()
            .is_ok_and(|m| m.file_type().is_block_device())
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = path;
        false
    }
}

pub(super) fn geometry(file: &File) -> Result<(u64, bool), VmmError> {
    let meta = file.metadata();
    if let Ok(info) = &meta {
        if info.is_file() && info.len() != 0 {
            return Ok((info.len(), false));
        }
        if info.is_dir() {
            return Err(VmmError::Storage("directory is not a disk".into()));
        }
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::FileTypeExt;
        if meta.map_err(io_error)?.file_type().is_block_device() {
            return length(file).map(|n| (n, true));
        }
    }
    #[cfg(windows)]
    {
        // GetFileInformationByHandle can fail, or report a zero length, for disks.
        length(file).map(|n| (n, true))
    }
    #[cfg(not(windows))]
    Err(VmmError::Storage(
        "expected a non-empty regular image or block device".into(),
    ))
}

#[cfg(any(windows, target_os = "linux"))]
fn checked(bytes: u64, returned: u32) -> Result<u64, VmmError> {
    if returned != 8 || bytes == 0 || bytes > i64::MAX as u64 {
        return Err(VmmError::Storage("invalid block device length".into()));
    }
    Ok(bytes)
}

#[cfg(windows)]
pub(super) fn length(file: &File) -> Result<u64, VmmError> {
    use std::{os::windows::io::AsRawHandle, ptr};
    const IOCTL_DISK_GET_LENGTH_INFO: u32 = 0x7405c;
    let mut bytes = 0u64;
    let mut returned = 0;
    // SAFETY: Synchronous handle, no input and one aligned LARGE_INTEGER output.
    let ok = unsafe {
        win::DeviceIoControl(
            file.as_raw_handle(),
            IOCTL_DISK_GET_LENGTH_INFO,
            ptr::null(),
            0,
            (&mut bytes as *mut u64).cast(),
            8,
            &mut returned,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io_error(io::Error::last_os_error()));
    }
    checked(bytes, returned)
}

#[cfg(target_os = "linux")]
fn length(file: &File) -> Result<u64, VmmError> {
    use std::ffi::c_ulong;
    use std::os::fd::AsRawFd;
    unsafe extern "C" {
        fn ioctl(fd: i32, request: c_ulong, ...) -> i32;
    }
    const BLKGETSIZE64: c_ulong = 0x80001272 | ((size_of::<usize>() as c_ulong) << 16);
    let mut bytes = 0u64;
    // SAFETY: the live fd is a block device and the kernel writes one u64.
    if unsafe { ioctl(file.as_raw_fd(), BLKGETSIZE64, &mut bytes as *mut u64) } < 0 {
        return Err(io_error(io::Error::last_os_error()));
    }
    checked(bytes, 8)
}

#[cfg(test)]
#[cfg(any(windows, target_os = "linux"))]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn physical_drive_paths_are_exact() {
        assert!(device_path(Path::new(r"\\.\PhysicalDrive12")));
        for path in [
            r"\\.\PhysicalDrive",
            r"\\.\PhysicalDrive0\file",
            r"\\.\pipe\name",
        ] {
            assert!(!device_path(Path::new(path)));
        }
    }

    #[test]
    fn length_preserves_large_disks_and_rejects_short_or_invalid_results() {
        assert_eq!(checked(5 << 40, 8).unwrap(), 5 << 40);
        for (n, returned) in [(0, 8), (512, 4), (u64::MAX, 8)] {
            assert!(checked(n, returned).is_err());
        }
        let file = File::open(concat!(env!("CARGO_MANIFEST_DIR"), "/src/raw.rs")).unwrap();
        assert!(length(&file).is_err());
        assert_eq!(
            geometry(&file).unwrap(),
            (file.metadata().unwrap().len(), false)
        );
    }
}
