//! Dedicated-handle advisory cross-process locks for virtual disk images.
//!
//! Each open backend holds a separate lock handle independent of its data I/O
//! handles, so read/write hot paths, share modes, handle pools, and async I/O
//! drivers remain untouched.
//!
//! Limitations:
//! - Coordinates compliant FyRun processes only; it does not block third-party
//!   tools that do not acquire this lock.
//! - Filesystems with unreliable locking semantics (for example 9p / WSL
//!   `/mnt/c` and some network mounts) cannot guarantee mutual exclusion across
//!   processes or hardlinks.
//! - Locks are released automatically by the OS on close or process exit,
//!   leaving no lock files behind.

use super::io_error;
use crate::VmmError;
use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
};

fn lock_conflict(path: &Path, writable: bool, os_err: &io::Error) -> VmmError {
    let kind = if writable {
        "exclusive write"
    } else {
        "shared read"
    };
    VmmError::Storage(format!(
        "cannot lock image {} ({kind}): {os_err} (another VM or process may be using this file)",
        path.display()
    ))
}

#[cfg(windows)]
mod os {
    use super::*;
    use std::os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, RawHandle},
    };

    #[repr(C)]
    #[derive(Default)]
    struct Overlapped {
        internal: usize,
        high: usize,
        offset: u32,
        offset_high: u32,
        event: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn ReOpenFile(file: RawHandle, access: u32, share: u32, flags: u32) -> RawHandle;
        fn LockFileEx(
            file: RawHandle,
            flags: u32,
            reserved: u32,
            bytes_low: u32,
            bytes_high: u32,
            overlapped: *mut Overlapped,
        ) -> i32;
    }

    pub(super) fn open_lock_path(path: &Path) -> Result<File, VmmError> {
        const FILE_SHARE_ALL: u32 = 7;
        File::options()
            .read(true)
            .share_mode(FILE_SHARE_ALL)
            .open(path)
            .map_err(|e| VmmError::Storage(format!("open {}: {e}", path.display())))
    }

    pub(super) fn reopen_lock_handle(file: &File) -> Result<File, VmmError> {
        const GENERIC_READ: u32 = 0x8000_0000;
        const FILE_SHARE_ALL: u32 = 7;
        // SAFETY: borrowed handle stays valid; opens a distinct synchronous
        // read-only handle with permissive share flags so data I/O is unaffected.
        let h = unsafe { ReOpenFile(file.as_raw_handle(), GENERIC_READ, FILE_SHARE_ALL, 0) };
        if h.is_null() || h as isize == -1 {
            return Err(io_error(io::Error::last_os_error()));
        }
        // SAFETY: ReOpenFile returned a new owned handle transferred once.
        Ok(unsafe { File::from_raw_handle(h) })
    }

    pub(super) fn apply_lock(file: &File, path: &Path, writable: bool) -> Result<(), VmmError> {
        const LOCKFILE_FAIL_IMMEDIATELY: u32 = 1;
        const LOCKFILE_EXCLUSIVE_LOCK: u32 = 2;
        let flags = LOCKFILE_FAIL_IMMEDIATELY | if writable { LOCKFILE_EXCLUSIVE_LOCK } else { 0 };
        let mut ov = Overlapped {
            offset: u32::MAX,
            offset_high: u32::MAX,
            ..Overlapped::default()
        };
        // SAFETY: live synchronous handle and initialized OVERLAPPED struct.
        // Byte u64::MAX lies far beyond MAX_VIRTUAL_SIZE.
        if unsafe { LockFileEx(file.as_raw_handle(), flags, 0, 1, 0, &mut ov) } != 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        if matches!(e.raw_os_error(), Some(32 | 33)) {
            Err(lock_conflict(path, writable, &e))
        } else {
            Err(VmmError::Storage(format!("lock {}: {e}", path.display())))
        }
    }
}

#[cfg(unix)]
mod os {
    use super::*;
    use std::os::fd::AsRawFd;

    pub(super) fn open_lock_path(path: &Path) -> Result<File, VmmError> {
        File::options()
            .read(true)
            .open(path)
            .map_err(|e| VmmError::Storage(format!("open {}: {e}", path.display())))
    }

    pub(super) fn reopen_lock_handle(file: &File) -> Result<File, VmmError> {
        file.try_clone().map_err(io_error)
    }

    pub(super) fn apply_lock(file: &File, path: &Path, writable: bool) -> Result<(), VmmError> {
        const LOCK_SH: i32 = 1;
        const LOCK_EX: i32 = 2;
        const LOCK_NB: i32 = 4;
        let op = if writable {
            LOCK_EX | LOCK_NB
        } else {
            LOCK_SH | LOCK_NB
        };
        unsafe extern "C" {
            fn flock(fd: i32, operation: i32) -> i32;
        }
        // SAFETY: live fd owned by `file`; non-blocking lock released on close/exit.
        if unsafe { flock(file.as_raw_fd(), op) } == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        if e.kind() == io::ErrorKind::WouldBlock {
            Err(lock_conflict(path, writable, &e))
        } else {
            Err(VmmError::Storage(format!("lock {}: {e}", path.display())))
        }
    }
}

/// Advisory cross-process lock held on a dedicated handle independent of data I/O.
#[derive(Debug)]
pub struct ImageLock {
    file: File,
    identity: (u64, u64),
    path: PathBuf,
}

impl ImageLock {
    pub fn acquire(path: impl AsRef<Path>, writable: bool) -> Result<Self, VmmError> {
        let path = path.as_ref();
        let file = os::open_lock_path(path)?;
        os::apply_lock(&file, path, writable)?;
        let identity = fyrun_host::fs_ops::handle_identity(&file)?;
        Ok(Self {
            file,
            identity,
            path: path.to_owned(),
        })
    }

    pub(crate) fn acquire_for_file(
        data_file: &File,
        path: &Path,
        writable: bool,
    ) -> Result<Self, VmmError> {
        let file = os::reopen_lock_handle(data_file)?;
        os::apply_lock(&file, path, writable)?;
        let identity = fyrun_host::fs_ops::handle_identity(&file)?;
        Ok(Self {
            file,
            identity,
            path: path.to_owned(),
        })
    }

    pub fn identity(&self) -> (u64, u64) {
        self.identity
    }

    /// Re-verifies that `self.path` still refers to the same locked file object.
    pub fn verify_path_identity(&self) -> Result<(), VmmError> {
        let current = fyrun_host::fs_ops::file_identity(&self.path)?;
        if current != self.identity {
            return Err(VmmError::Storage(format!(
                "image {} was replaced while locked (expected {:?}, found {:?})",
                self.path.display(),
                self.identity,
                current
            )));
        }
        Ok(())
    }

    pub fn file(&self) -> &File {
        &self.file
    }
}

/// Probes non-blockingly whether another VM/process holds a lock on `path`.
pub(crate) fn is_image_in_use(path: &Path) -> bool {
    match ImageLock::acquire(path, true) {
        Ok(_) => false,
        Err(VmmError::Storage(msg)) => msg.contains("cannot lock image"),
        Err(_) => false,
    }
}
