//! Cross-platform OS event / doorbell notifier (`HostEvent`) backed by Win32 Event or Linux `eventfd`.

use std::time::Duration;

use vmm_contracts::{NotifierHandle, VmmError};

/// Outcome of waiting on a [`HostEvent`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitOutcome {
    Signaled,
    TimedOut,
}

#[cfg(all(windows, target_arch = "x86_64"))]
mod os {
    use std::io;
    use std::ptr;
    use std::time::Duration;

    use vmm_contracts::{NotifierHandle, VmmError};
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};

    use super::WaitOutcome;

    pub(super) struct EventInner {
        pub(super) handle: HANDLE,
    }

    impl EventInner {
        pub(super) fn new() -> Result<Self, VmmError> {
            // SAFETY: Null security/name pointers create an unnamed auto-reset event initially nonsignaled.
            let handle = unsafe { CreateEventW(ptr::null(), 0, 0, ptr::null()) };
            if handle.is_null() {
                return Err(VmmError::Device(format!(
                    "CreateEventW failed: {}",
                    io::Error::last_os_error()
                )));
            }
            Ok(Self { handle })
        }

        pub(super) fn signal(&self) -> Result<(), VmmError> {
            // SAFETY: `self.handle` is a live Win32 event handle owned by `EventInner`.
            if unsafe { SetEvent(self.handle) } == 0 {
                return Err(VmmError::Device(format!(
                    "SetEvent failed: {}",
                    io::Error::last_os_error()
                )));
            }
            Ok(())
        }

        pub(super) fn wait_timeout(&self, timeout: Duration) -> Result<WaitOutcome, VmmError> {
            // Clamp below `INFINITE` (`u32::MAX`) so finite durations never become unbounded waits,
            // and round non-zero sub-millisecond durations up to 1 ms.
            let raw_ms = u32::try_from(timeout.as_millis())
                .unwrap_or(u32::MAX - 1)
                .min(u32::MAX - 1);
            let ms = if raw_ms == 0 && !timeout.is_zero() {
                1
            } else {
                raw_ms
            };
            // SAFETY: `self.handle` is a live Win32 event handle owned by `EventInner`.
            let rc = unsafe { WaitForSingleObject(self.handle, ms) };
            match rc {
                WAIT_OBJECT_0 => Ok(WaitOutcome::Signaled),
                WAIT_TIMEOUT => Ok(WaitOutcome::TimedOut),
                other => Err(VmmError::Device(format!(
                    "WaitForSingleObject returned {other:#x}: {}",
                    io::Error::last_os_error()
                ))),
            }
        }

        pub(super) fn notifier_handle(&self) -> NotifierHandle {
            NotifierHandle::WindowsEvent(self.handle as usize)
        }
    }

    impl Drop for EventInner {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                // SAFETY: `self.handle` is uniquely owned and closed once when `EventInner` drops.
                if unsafe { CloseHandle(self.handle) } == 0 {
                    eprintln!("close event: {}", io::Error::last_os_error());
                }
                self.handle = ptr::null_mut();
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod os {
    use std::ffi::{c_int, c_uint, c_void};
    use std::io;
    use std::mem::size_of;
    use std::time::{Duration, Instant};

    use vmm_contracts::{NotifierHandle, VmmError};

    use super::WaitOutcome;

    const EFD_NONBLOCK: c_int = 0x800;
    const EFD_CLOEXEC: c_int = 0x80000;
    const POLLIN: i16 = 0x0001;
    const POLLERR: i16 = 0x0008;
    const POLLNVAL: i16 = 0x0020;

    #[repr(C)]
    struct PollFd {
        fd: c_int,
        events: i16,
        revents: i16,
    }

    unsafe extern "C" {
        fn eventfd(initval: c_uint, flags: c_int) -> c_int;
        fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
        fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
        fn poll(fds: *mut PollFd, nfds: usize, timeout: c_int) -> c_int;
        fn close(fd: c_int) -> c_int;
    }

    pub(super) struct EventInner {
        pub(super) fd: i32,
    }

    impl EventInner {
        pub(super) fn new() -> Result<Self, VmmError> {
            // SAFETY: Creating a fresh non-blocking, close-on-exec Linux eventfd with initial count 0.
            let fd = unsafe { eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC) };
            if fd < 0 {
                return Err(VmmError::Device(format!(
                    "eventfd failed: {}",
                    io::Error::last_os_error()
                )));
            }
            Ok(Self { fd })
        }

        pub(super) fn signal(&self) -> Result<(), VmmError> {
            let inc: u64 = 1;
            loop {
                // SAFETY: `self.fd` is a valid eventfd and `&inc` points to 8 readable bytes.
                let written =
                    unsafe { write(self.fd, (&raw const inc).cast::<c_void>(), size_of::<u64>()) };
                if written == size_of::<u64>() as isize {
                    return Ok(());
                }
                let err = io::Error::last_os_error();
                match err.kind() {
                    io::ErrorKind::Interrupted => continue,
                    // Counter saturated at `u64::MAX - 1`: already maximally signaled.
                    io::ErrorKind::WouldBlock => return Ok(()),
                    _ => return Err(VmmError::Device(format!("eventfd write failed: {err}"))),
                }
            }
        }

        fn try_drain(&self) -> Result<WaitOutcome, VmmError> {
            let mut val: u64 = 0;
            loop {
                // SAFETY: `self.fd` is a valid non-blocking eventfd and `&mut val` is 8 writable bytes.
                let n = unsafe { read(self.fd, (&raw mut val).cast::<c_void>(), size_of::<u64>()) };
                if n == size_of::<u64>() as isize {
                    return Ok(WaitOutcome::Signaled);
                }
                let err = io::Error::last_os_error();
                match err.kind() {
                    io::ErrorKind::Interrupted => continue,
                    io::ErrorKind::WouldBlock => return Ok(WaitOutcome::TimedOut),
                    _ => return Err(VmmError::Device(format!("eventfd read failed: {err}"))),
                }
            }
        }

        pub(super) fn wait_timeout(&self, timeout: Duration) -> Result<WaitOutcome, VmmError> {
            if self.try_drain()? == WaitOutcome::Signaled {
                return Ok(WaitOutcome::Signaled);
            }
            if timeout.is_zero() {
                return Ok(WaitOutcome::TimedOut);
            }
            let deadline = Instant::now().checked_add(timeout);
            loop {
                let remaining = match deadline {
                    Some(end) => end.saturating_duration_since(Instant::now()),
                    None => Duration::from_millis(i32::MAX as u64),
                };
                let raw_ms = i32::try_from(remaining.as_millis()).unwrap_or(i32::MAX);
                let timeout_ms = if raw_ms == 0 && !remaining.is_zero() {
                    1
                } else {
                    raw_ms
                };
                let mut pfd = PollFd {
                    fd: self.fd,
                    events: POLLIN,
                    revents: 0,
                };
                // SAFETY: `pfd` is a valid 1-element `pollfd` slice for `self.fd`.
                let rc = unsafe { poll(&raw mut pfd, 1, timeout_ms) };
                if rc == 0 {
                    return Ok(WaitOutcome::TimedOut);
                }
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(VmmError::Device(format!("eventfd poll failed: {err}")));
                }
                if (pfd.revents & (POLLERR | POLLNVAL)) != 0 {
                    return Err(VmmError::Device(format!(
                        "eventfd poll error revents={:#x}",
                        pfd.revents
                    )));
                }
                if self.try_drain()? == WaitOutcome::Signaled {
                    return Ok(WaitOutcome::Signaled);
                }
                if remaining.is_zero() {
                    return Ok(WaitOutcome::TimedOut);
                }
            }
        }

        pub(super) fn notifier_handle(&self) -> NotifierHandle {
            NotifierHandle::LinuxEventFd(self.fd)
        }
    }

    impl Drop for EventInner {
        fn drop(&mut self) {
            if self.fd >= 0 {
                // SAFETY: `self.fd` is uniquely owned and closed once when `EventInner` drops.
                if unsafe { close(self.fd) } < 0 {
                    eprintln!("close eventfd: {}", io::Error::last_os_error());
                }
                self.fd = -1;
            }
        }
    }
}

#[cfg(not(any(all(windows, target_arch = "x86_64"), target_os = "linux")))]
mod os {
    use super::WaitOutcome;
    use std::time::Duration;
    use vmm_contracts::{NotifierHandle, VmmError};

    pub(super) struct EventInner;

    impl EventInner {
        pub(super) fn new() -> Result<Self, VmmError> {
            Err(VmmError::Unsupported(
                "HostEvent requires Windows x86_64 or Linux",
            ))
        }

        pub(super) fn signal(&self) -> Result<(), VmmError> {
            Err(VmmError::Unsupported(
                "HostEvent requires Windows x86_64 or Linux",
            ))
        }

        pub(super) fn wait_timeout(&self, _timeout: Duration) -> Result<WaitOutcome, VmmError> {
            Err(VmmError::Unsupported(
                "HostEvent requires Windows x86_64 or Linux",
            ))
        }

        pub(super) fn notifier_handle(&self) -> NotifierHandle {
            NotifierHandle::Mock(0)
        }
    }
}

/// RAII auto-reset OS event usable across threads and with hypervisor doorbell registration.
pub struct HostEvent {
    inner: os::EventInner,
}

// SAFETY: Win32 Event handles and Linux `eventfd` descriptors are kernel-synchronized and safe
// to transfer or signal/wait concurrently across threads while `HostEvent` remains alive.
unsafe impl Send for HostEvent {}
// SAFETY: Concurrent `signal()` and `wait_timeout()` calls operate solely on the kernel object.
unsafe impl Sync for HostEvent {}

impl HostEvent {
    #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
    pub(crate) fn import(resource: crate::ipc::Resource) -> Self {
        #[cfg(windows)]
        let inner = os::EventInner {
            handle: std::os::windows::io::IntoRawHandle::into_raw_handle(resource),
        };
        #[cfg(target_os = "linux")]
        let inner = os::EventInner {
            fd: std::os::fd::IntoRawFd::into_raw_fd(resource),
        };
        Self { inner }
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    pub fn export_to(
        &self,
        child: &crate::ContainedProcess,
        stream: &mut crate::IpcStream,
    ) -> std::io::Result<()> {
        use std::os::windows::io::BorrowedHandle;
        use windows_sys::Win32::System::Threading::{
            EVENT_MODIFY_STATE, SYNCHRONIZATION_SYNCHRONIZE,
        };
        // SAFETY: The event stays live for the entire call.
        stream.export(
            child,
            unsafe { BorrowedHandle::borrow_raw(self.inner.handle) },
            EVENT_MODIFY_STATE | SYNCHRONIZATION_SYNCHRONIZE,
        )
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub fn export_to(
        &self,
        child: &crate::ContainedProcess,
        stream: &mut crate::IpcStream,
    ) -> std::io::Result<()> {
        use std::os::fd::BorrowedFd;
        // SAFETY: The event stays live for the entire call.
        stream.send_fd(child, unsafe { BorrowedFd::borrow_raw(self.inner.fd) })
    }

    /// Creates an initially non-signaled auto-reset OS event.
    pub fn new() -> Result<Self, VmmError> {
        Ok(Self {
            inner: os::EventInner::new()?,
        })
    }

    /// Signals the event, waking a waiting thread or leaving it pending for the next wait.
    pub fn signal(&self) -> Result<(), VmmError> {
        self.inner.signal()
    }

    /// Waits up to `timeout` for the event to become signaled, consuming the signal on success.
    pub fn wait_timeout(&self, timeout: Duration) -> Result<WaitOutcome, VmmError> {
        self.inner.wait_timeout(timeout)
    }

    /// Non-blocking check for a pending signal.
    pub fn try_wait(&self) -> Result<WaitOutcome, VmmError> {
        self.inner.wait_timeout(Duration::ZERO)
    }

    /// Returns the raw platform notifier descriptor for hypervisor doorbell registration.
    pub fn notifier_handle(&self) -> NotifierHandle {
        self.inner.notifier_handle()
    }
}
