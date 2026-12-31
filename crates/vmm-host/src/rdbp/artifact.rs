//! Keep the verified image pinned until CreateProcessW/exec has completed.
use super::sha256;
use crate::{ContainedProcess, ProcessSpec};
use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

#[cfg(windows)]
fn pin(path: &Path) -> io::Result<(File, PathBuf)> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
    let path = path.canonicalize()?;
    let image = File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(&path)?;
    Ok((image, path))
}

#[cfg(target_os = "linux")]
fn pin(path: &Path) -> io::Result<(File, PathBuf)> {
    use std::io::Seek;
    use std::os::fd::{AsRawFd, FromRawFd};
    unsafe extern "C" {
        fn memfd_create(name: *const std::ffi::c_char, flags: u32) -> i32;
        fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    }
    const MFD_CLOEXEC: u32 = 1;
    const MFD_ALLOW_SEALING: u32 = 2;
    const F_ADD_SEALS: i32 = 1033;
    const SEAL_WRITE_GROW_SHRINK_AND_SEAL: i32 = 0xf;
    let mut source = File::open(path)?;
    // SAFETY: Static NUL-terminated name and scalar flags.
    let fd = unsafe { memfd_create(c"rdbp-worker".as_ptr(), MFD_CLOEXEC | MFD_ALLOW_SEALING) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: Successful memfd_create returns a fresh descriptor.
    let mut image = unsafe { File::from_raw_fd(fd) };
    io::copy(&mut source, &mut image)?;
    // SAFETY: The private executable snapshot has no other writers or mappings.
    if unsafe {
        fcntl(
            image.as_raw_fd(),
            F_ADD_SEALS,
            SEAL_WRITE_GROW_SHRINK_AND_SEAL,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    image.rewind()?;
    Ok((image, PathBuf::from(format!("/proc/self/fd/{fd}"))))
}

pub(super) fn spawn(
    path: &Path,
    expected: &str,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
) -> io::Result<ContainedProcess> {
    let (image, program) = pin(path)?;
    if expected.len() != 64 || sha256::hash_file(image.try_clone()?)? != expected {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "RDBP SHA-256 mismatch",
        ));
    }
    let child =
        ContainedProcess::spawn(ProcessSpec::new(program).args(args)).map_err(io::Error::other)?;
    drop(image);
    Ok(child)
}
