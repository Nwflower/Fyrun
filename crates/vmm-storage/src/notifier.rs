use std::io;
use vmm_contracts::{NotifierHandle, VmmError};

#[derive(Default)]
pub(crate) enum Notifier {
    #[default]
    None,
    Mock(u64, u64),
    #[cfg(windows)]
    Event(std::os::windows::io::OwnedHandle),
    #[cfg(target_os = "linux")]
    EventFd(std::fs::File),
}

impl Notifier {
    pub fn new(handle: Option<NotifierHandle>) -> Result<Self, VmmError> {
        match handle {
            None => Ok(Self::None),
            Some(NotifierHandle::Mock(id)) => Ok(Self::Mock(id, 0)),
            #[cfg(windows)]
            Some(NotifierHandle::WindowsEvent(h)) if h > 3 && h <= isize::MAX as usize => {
                windows::duplicate(h)
            }
            #[cfg(target_os = "linux")]
            Some(NotifierHandle::LinuxEventFd(fd)) => duplicate_eventfd(fd),
            _ => Err(VmmError::Unsupported("invalid or foreign block notifier")),
        }
    }

    pub fn signal(&mut self) -> Result<(), VmmError> {
        match self {
            Self::None => Ok(()),
            Self::Mock(_, count) => {
                *count = count.saturating_add(1);
                Ok(())
            }
            #[cfg(windows)]
            Self::Event(handle) => windows::signal(handle),
            #[cfg(target_os = "linux")]
            Self::EventFd(file) => {
                use io::Write;
                loop {
                    match file.write(&1u64.to_ne_bytes()) {
                        Ok(8) => return Ok(()),
                        Ok(_) => return Err(VmmError::Storage("short eventfd write".into())),
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                        Err(e) => return Err(VmmError::Storage(format!("eventfd write: {e}"))),
                    }
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn duplicate_eventfd(fd: i32) -> Result<Notifier, VmmError> {
    use std::{
        fs::{File, read_link},
        os::fd::FromRawFd,
    };
    unsafe extern "C" {
        fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    }
    let invalid = VmmError::Unsupported("expected nonblocking Linux eventfd");
    // SAFETY: F_DUPFD_CLOEXEC validates the untrusted integer in the kernel.
    let copy = unsafe { fcntl(fd, 1030, 3i32) };
    if copy < 0 {
        return Err(VmmError::Storage(format!(
            "duplicate eventfd: {}",
            io::Error::last_os_error()
        )));
    }
    // SAFETY: fcntl returned a fresh owned descriptor.
    let file = unsafe { File::from_raw_fd(copy) };
    // SAFETY: copy remains open and F_GETFL has no variadic argument.
    let flags = unsafe { fcntl(copy, 3) };
    if flags < 0 {
        return Err(VmmError::Storage(format!(
            "eventfd flags: {}",
            io::Error::last_os_error()
        )));
    }
    if flags & 0x800 == 0
        || read_link(format!("/proc/self/fd/{copy}")).map_err(super::raw::io_error)?
            != std::path::Path::new("anon_inode:[eventfd]")
    {
        return Err(invalid);
    }
    Ok(Notifier::EventFd(file))
}

#[cfg(windows)]
mod windows {
    use super::*;
    use std::{
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
        ptr,
    };

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> RawHandle;
        fn DuplicateHandle(
            src: RawHandle,
            h: RawHandle,
            dst: RawHandle,
            out: *mut RawHandle,
            access: u32,
            inherit: i32,
            options: u32,
        ) -> i32;
        fn SetEvent(h: RawHandle) -> i32;
    }

    pub fn duplicate(h: usize) -> Result<Notifier, VmmError> {
        let mut copy = ptr::null_mut();
        // SAFETY: pseudo process handle is valid in the current process.
        let process = unsafe { GetCurrentProcess() };
        // SAFETY: kernel validates source handle; output storage is live and writable.
        if unsafe { DuplicateHandle(process, h as RawHandle, process, &mut copy, 2, 0, 0) } == 0 {
            return Err(VmmError::Storage(format!(
                "duplicate event: {}",
                io::Error::last_os_error()
            )));
        }
        // SAFETY: success transfers ownership of one new non-inheritable event handle.
        Ok(Notifier::Event(unsafe {
            OwnedHandle::from_raw_handle(copy)
        }))
    }

    pub fn signal(h: &OwnedHandle) -> Result<(), VmmError> {
        // SAFETY: the duplicate is owned for the duration of this synchronous call.
        if unsafe { SetEvent(h.as_raw_handle()) } == 0 {
            return Err(VmmError::Storage(format!(
                "SetEvent: {}",
                io::Error::last_os_error()
            )));
        }
        Ok(())
    }
}
