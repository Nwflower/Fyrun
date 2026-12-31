use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr;
use windows_sys::Win32::Foundation::{
    ERROR_IO_PENDING, ERROR_NOT_FOUND, ERROR_OPERATION_ABORTED, GENERIC_READ, GENERIC_WRITE,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, OPEN_EXISTING, ReadFile, WriteFile,
};
use windows_sys::Win32::System::IO::{
    CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, WaitForMultipleObjects, WaitForSingleObject,
};

// CTL_CODE(FILE_DEVICE_UNKNOWN, 6, METHOD_BUFFERED, FILE_ANY_ACCESS).
const TAP_WIN_IOCTL_SET_MEDIA_STATUS: u32 = 0x0022_0018;

fn bare(name: &str) -> &str {
    name.strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .unwrap_or(name)
}

pub(super) fn valid(name: &str) -> bool {
    let guid = bare(name);
    guid.len() == 36
        && guid.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

const TAP_WIN_IOCTL_GET_MTU: u32 = 0x0022_000c;

pub(super) struct Tap {
    file: OwnedHandle,
    event: OwnedHandle,
    rx_event: OwnedHandle,
    rx: Box<std::cell::UnsafeCell<ReadSlot>>,
    pending: bool,
    media: bool,
}

struct ReadSlot {
    request: OVERLAPPED,
    bytes: [u8; super::MAX_FRAME + 1],
}

// SAFETY: One worker owns both events and the file. Only the kernel can access
// the stable boxed slot between submission and drain, even when Tap moves.
unsafe impl Send for Tap {}

enum Request<'a> {
    Media(u32),
    Mtu(&'a mut u32),
    Write(&'a [u8]),
}

fn event() -> io::Result<OwnedHandle> {
    // SAFETY: Unnamed manual-reset event with default security.
    let event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
    if event.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: The event handle is valid and has no other owner.
    Ok(unsafe { OwnedHandle::from_raw_handle(event) })
}

impl Tap {
    pub fn open(name: &str) -> io::Result<Self> {
        let path = format!(r"\\.\Global\{{{}}}.tap", bare(name));
        let wide = crate::win32::wide(path.as_ref())?;
        // SAFETY: A terminated, GUID-only device path with no shared access,
        // inherited handle, custom security descriptor or template.
        let file = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        };
        if file == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: The fresh, valid device is transferred once to its owner.
        let file = unsafe { OwnedHandle::from_raw_handle(file) };
        let mut tap = Self::from_file(file)?;
        let mut mtu = 0;
        if tap.transfer(Request::Mtu(&mut mtu), 1000)? != 4 || mtu == 0 {
            return Err(io::Error::other("invalid TAP MTU response"));
        }
        if mtu as usize > super::MAX_FRAME - 14 {
            return Err(io::Error::other(format!(
                "TAP MTU {mtu} exceeds bridge capacity"
            )));
        }
        tap.media = true;
        tap.transfer(Request::Media(1), 1000)?;
        Ok(tap)
    }

    fn from_file(file: OwnedHandle) -> io::Result<Self> {
        Ok(Self {
            file,
            event: event()?,
            rx_event: event()?,
            rx: Box::new(std::cell::UnsafeCell::new(ReadSlot {
                request: OVERLAPPED::default(),
                bytes: [0; super::MAX_FRAME + 1],
            })),
            pending: false,
            media: false,
        })
    }

    pub fn read(
        &mut self,
        buf: &mut [u8],
        wait: bool,
        wake: &crate::HostEvent,
    ) -> io::Result<Option<usize>> {
        let vmm_contracts::NotifierHandle::WindowsEvent(signal) = wake.notifier_handle() else {
            return Err(io::Error::other("invalid TAP wake handle"));
        };
        let file = self.file.as_raw_handle();
        let event = self.rx_event.as_raw_handle();
        let slot = self.rx.get();
        // SAFETY: No Rust borrow of the slot while pending. The event and file stay
        // live through completion. Drop cancels and drains before freeing the box.
        unsafe {
            let request = &raw mut (*slot).request;
            if !self.pending {
                request.write(OVERLAPPED {
                    hEvent: event,
                    ..Default::default()
                });
                let ok = ReadFile(
                    file,
                    (&raw mut (*slot).bytes).cast(),
                    (super::MAX_FRAME + 1) as u32,
                    ptr::null_mut(),
                    request,
                );
                if ok == 0 {
                    let e = io::Error::last_os_error();
                    if e.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                        return Err(e);
                    }
                    self.pending = true;
                }
            }
            if self.pending {
                // TX and stop share the auto-reset doorbell. Only RX completion
                // allows reusing the slot. The long timeout guards a failed wake.
                let handles = [event, signal as *mut _];
                match WaitForMultipleObjects(2, handles.as_ptr(), 0, if wait { 1000 } else { 0 }) {
                    WAIT_OBJECT_0 => {}
                    1 | WAIT_TIMEOUT => return Ok(None),
                    _ => return Err(io::Error::last_os_error()),
                }
            }
            let mut n = 0;
            let ok = GetOverlappedResult(file, request, &mut n, 1);
            self.pending = false;
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            let n = n as usize;
            let dst = buf
                .get_mut(..n)
                .ok_or_else(|| io::Error::other("short TAP receive buffer"))?;
            dst.copy_from_slice(&(&(*slot).bytes)[..n]);
            Ok(Some(n))
        }
    }

    pub fn write(&mut self, frame: &[u8]) -> io::Result<usize> {
        self.transfer(Request::Write(frame), 250)
    }

    // One operation at a time. Cancellation is only a request, so always
    // drain the OVERLAPPED before releasing any of the borrowed storage.
    fn transfer(&mut self, op: Request<'_>, timeout: u32) -> io::Result<usize> {
        let file = self.file.as_raw_handle();
        let event = self.event.as_raw_handle();
        let mut overlapped = OVERLAPPED {
            hEvent: event,
            ..Default::default()
        };
        let request = &raw mut overlapped;
        let media = match op {
            Request::Media(value) => value,
            _ => 0,
        };
        let mut output = 0u32;
        // SAFETY: All buffers and the request stay at fixed addresses until
        // terminal completion. The event is exclusively used by this request.
        let done = unsafe {
            match op {
                Request::Media(_) => DeviceIoControl(
                    file,
                    TAP_WIN_IOCTL_SET_MEDIA_STATUS,
                    (&raw const media).cast(),
                    4,
                    (&raw mut output).cast(),
                    4,
                    ptr::null_mut(),
                    request,
                ),
                Request::Mtu(mtu) => DeviceIoControl(
                    file,
                    TAP_WIN_IOCTL_GET_MTU,
                    ptr::null(),
                    0,
                    ptr::from_mut(mtu).cast(),
                    4,
                    ptr::null_mut(),
                    request,
                ),
                Request::Write(buf) => WriteFile(
                    file,
                    buf.as_ptr(),
                    buf.len().min(u32::MAX as usize) as u32,
                    ptr::null_mut(),
                    request,
                ),
            }
        };
        let mut failed = None;
        let mut timed_out = false;
        if done == 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                return Err(e);
            }
            // SAFETY: The live event is signalled on completion of this request.
            let wait = unsafe { WaitForSingleObject(event, timeout) };
            if wait != WAIT_OBJECT_0 {
                timed_out = wait == WAIT_TIMEOUT;
                if !timed_out {
                    failed = Some(io::Error::last_os_error());
                }
                // SAFETY: Same file and live request. Completion may have raced us.
                if unsafe { CancelIoEx(file, request) } == 0 {
                    let e = io::Error::last_os_error();
                    if e.raw_os_error() != Some(ERROR_NOT_FOUND as i32) {
                        failed = Some(e);
                    }
                }
            }
        }
        let mut bytes = 0;
        // SAFETY: TRUE waits for the final status even on cancellation. Both
        // request and buffers are live and bytes is writable until return.
        let ok = unsafe { GetOverlappedResult(file, request, &mut bytes, 1) };
        if let Some(e) = failed {
            return Err(e);
        }
        if ok == 0 {
            let e = io::Error::last_os_error();
            if timed_out && e.raw_os_error() == Some(ERROR_OPERATION_ABORTED as i32) {
                return Err(io::ErrorKind::TimedOut.into());
            }
            return Err(e);
        }
        Ok(bytes as usize)
    }
}

impl Tap {
    fn shutdown(&mut self, control: impl FnOnce(&mut Self, Request<'_>) -> io::Result<usize>) {
        if std::mem::take(&mut self.pending) {
            let file = self.file.as_raw_handle();
            let mut n = 0;
            // SAFETY: This is the exact outstanding slot. Drain even if completion
            // races cancellation, before releasing the buffer, file or RX event.
            unsafe {
                let request = &raw mut (*self.rx.get()).request;
                if CancelIoEx(file, request) == 0 {
                    let e = io::Error::last_os_error();
                    if e.raw_os_error() != Some(ERROR_NOT_FOUND as i32) {
                        eprintln!("TAP cancel read: {e}");
                    }
                }
                if GetOverlappedResult(file, request, &mut n, 1) == 0 {
                    let e = io::Error::last_os_error();
                    if e.raw_os_error() != Some(ERROR_OPERATION_ABORTED as i32) {
                        eprintln!("TAP drain read: {e}");
                    }
                }
            }
        }
        if std::mem::take(&mut self.media)
            && let Err(e) = control(self, Request::Media(0))
        {
            eprintln!("TAP media down: {e}");
        }
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        self.shutdown(|tap, op| tap.transfer(op, 1000));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_OUTBOUND;
    use windows_sys::Win32::System::Pipes::CreateNamedPipeW;

    #[test]
    fn real_overlapped_read_survives_timeouts_and_wakes_then_drains_before_media_down() {
        let path = format!(r"\\.\pipe\reims-tap-{}", std::process::id());
        let wide = crate::win32::wide(path.as_ref()).unwrap();
        // SAFETY: Local test pipe, valid NUL-terminated name and no inheritance.
        let server = unsafe {
            CreateNamedPipeW(
                wide.as_ptr(),
                PIPE_ACCESS_OUTBOUND,
                0,
                1,
                4096,
                4096,
                0,
                ptr::null(),
            )
        };
        assert_ne!(server, INVALID_HANDLE_VALUE);
        // SAFETY: CreateNamedPipeW returned one owned synchronous writer.
        let mut writer = unsafe { File::from_raw_handle(server) };
        let reader = OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OVERLAPPED)
            .open(path)
            .unwrap();
        let mut tap = Tap::from_file(reader.into()).unwrap();
        let wake = crate::HostEvent::new().unwrap();
        let mut buf = [0u8; 2049];
        for _ in 0..500 {
            assert_eq!(tap.read(&mut buf, false, &wake).unwrap(), None);
            assert!(tap.pending);
        }
        wake.signal().unwrap();
        assert_eq!(tap.read(&mut buf, true, &wake).unwrap(), None);
        assert!(tap.pending);
        writer.write_all(&[7; 60]).unwrap();
        assert_eq!(tap.read(&mut buf, true, &wake).unwrap(), Some(60));
        assert_eq!(&buf[..60], &[7; 60]);
        assert!(!tap.pending);
        assert_eq!(tap.read(&mut buf, false, &wake).unwrap(), None);
        tap.media = true;
        let mut reset = false;
        tap.shutdown(|t, op| {
            assert!(!t.pending);
            assert!(matches!(op, Request::Media(0)));
            reset = true;
            Ok(4)
        });
        assert!(reset);
        assert!(!tap.media);
        assert_eq!(tap.read(&mut buf, false, &wake).unwrap(), None);
        drop(tap);
    }
}
