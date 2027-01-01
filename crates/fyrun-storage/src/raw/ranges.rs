//! Find the next native sparse-file boundary; use a bounded read on filesystems
//! that do not implement allocation queries.
use super::*;

impl RawImageBackend {
    pub(crate) fn allocation(&self, at: u64, end: u64) -> Result<(bool, u64), VmmError> {
        if self.image.device {
            return Ok((true, end));
        }
        #[cfg(any(windows, target_os = "linux"))]
        if let Some((data, boundary)) = query(&self.image.file, at, end)?
            && boundary > at
        {
            return Ok((data, end.min(boundary)));
        }
        let mut bytes = [0; 65536];
        let n = (end - at).min(bytes.len() as u64) as usize;
        self.image.read(at, &mut bytes[..n])?;
        Ok((bytes[..n].iter().any(|&b| b != 0), at + n as u64))
    }
}

#[cfg(windows)]
fn query(file: &File, at: u64, end: u64) -> Result<Option<(bool, u64)>, VmmError> {
    use std::{os::windows::io::AsRawHandle, ptr};
    const FSCTL_QUERY_ALLOCATED_RANGES: u32 = 0x940cf;
    let range = [at, end - at];
    let mut first = [0u64; 2];
    let mut returned = 0;
    // SAFETY: Both live buffers hold exactly one FILE_ALLOCATED_RANGE_BUFFER.
    let ok = unsafe {
        win::DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_QUERY_ALLOCATED_RANGES,
            range.as_ptr().cast(),
            16,
            first.as_mut_ptr().cast(),
            16,
            &mut returned,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(1 | 50 | 87) => return Ok(None),
            Some(234) if returned == 16 => {} // ERROR_MORE_DATA, first range valid
            _ => return Err(io_error(e)),
        }
    }
    Ok(if returned == 0 {
        Some((false, end))
    } else if returned != 16 {
        None
    } else if first[0] > at {
        Some((false, first[0]))
    } else {
        Some((true, first[0].saturating_add(first[1])))
    })
}

#[cfg(target_os = "linux")]
fn query(file: &File, at: u64, end: u64) -> Result<Option<(bool, u64)>, VmmError> {
    use std::os::fd::AsRawFd;
    unsafe extern "C" {
        fn lseek64(fd: i32, offset: i64, whence: i32) -> i64;
    }
    for whence in [3, 4] {
        // SEEK_DATA, SEEK_HOLE
        // SAFETY: The live descriptor is only read through positioned I/O.
        let next = unsafe { lseek64(file.as_raw_fd(), at as i64, whence) };
        if next < 0 {
            let e = io::Error::last_os_error();
            return match e.raw_os_error() {
                Some(6) => Ok(Some((whence == 4, end))),
                Some(22 | 95) => Ok(None),
                _ => Err(io_error(e)),
            };
        }
        if next as u64 > at {
            return Ok(Some((whence == 4, next as u64)));
        }
    }
    Ok(None)
}
