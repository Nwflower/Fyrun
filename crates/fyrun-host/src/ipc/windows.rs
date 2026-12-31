use super::*;
use crate::win32::{millis, wide};
use std::cell::Cell;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr;
use std::sync::Mutex;
use windows_sys::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_NOT_FOUND,
    ERROR_OPERATION_ABORTED, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, ERROR_SEM_TIMEOUT,
    GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, OPEN_EXISTING,
    PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_REJECT_REMOTE_CLIENTS, PIPE_UNLIMITED_INSTANCES,
    WaitNamedPipeW,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};

fn path(address: &IpcAddress) -> io::Result<Vec<u16>> {
    let IpcAddress::NamedPipe(name) = address else {
        return Err(invalid("expected a Windows pipe"));
    };
    let Some(suffix) = name.strip_prefix(r"\\.\pipe\") else {
        return Err(invalid("expected a local named pipe"));
    };
    if suffix.is_empty() || suffix.contains(['\\', '/']) {
        return Err(invalid("invalid pipe name"));
    }
    wide(name.as_ref())
}

fn event() -> io::Result<OwnedHandle> {
    // SAFETY: Null attributes/name create an unnamed, non-inheritable manual reset event.
    let handle = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: This is the sole owner of the fresh non-null event.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

fn server(name: &[u16], first: bool) -> io::Result<OwnedHandle> {
    let mut flags = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
    if first {
        flags |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    // SAFETY: path() supplies a terminated name. Default security, byte mode, local clients only.
    let handle = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            flags,
            PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            65536,
            65536,
            0,
            ptr::null(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: This fresh successful pipe instance is transferred exactly once.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

pub(super) struct Listener {
    name: Vec<u16>,
    ready: Mutex<OwnedHandle>,
    stop: OwnedHandle,
}

impl Listener {
    pub(super) fn bind(address: &IpcAddress) -> io::Result<Self> {
        let name = path(address)?;
        Ok(Self {
            ready: Mutex::new(server(&name, true)?),
            name,
            stop: event()?,
        })
    }

    pub(super) fn shutdown(&self) -> io::Result<()> {
        // SAFETY: The listener retains the manual-reset event across all concurrent accepts.
        if unsafe { SetEvent(self.stop.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn stopped(&self) -> io::Result<bool> {
        // SAFETY: Polling the live event never resets it.
        match unsafe { WaitForSingleObject(self.stop.as_raw_handle(), 0) } {
            WAIT_TIMEOUT => Ok(false),
            WAIT_OBJECT_0 => Ok(true),
            _ => Err(io::Error::last_os_error()),
        }
    }

    pub(super) fn accept(&self, timeout: Option<Duration>) -> io::Result<Option<Stream>> {
        let start = Instant::now();
        let mut ready = self
            .ready
            .try_lock()
            .map_err(|_| io::Error::other("acceptor unavailable"))?;
        while !self.stopped()? {
            let remaining = timeout.map(|t| t.saturating_sub(start.elapsed()));
            match transfer(&ready, Operation::Accept(&self.stop), remaining) {
                Ok(_) => {
                    let next = server(&self.name, false)?;
                    let connected = std::mem::replace(&mut *ready, next);
                    return if self.stopped()? {
                        Ok(None)
                    } else {
                        Ok(Some(Stream::new(connected)))
                    };
                }
                Err(err) if err.kind() == io::ErrorKind::TimedOut => return Ok(None),
                Err(err) if err.raw_os_error() == Some(ERROR_NO_DATA as i32) => {
                    // A client opened and disconnected before ConnectNamedPipe.
                    *ready = server(&self.name, false)?;
                    if timeout.is_some_and(|limit| start.elapsed() >= limit) {
                        return Ok(None);
                    }
                }
                Err(err) => return Err(err),
            }
        }
        Ok(None)
    }
}

pub(super) fn connect(address: &IpcAddress, timeout: Duration) -> io::Result<Stream> {
    let name = path(address)?;
    let start = Instant::now();
    loop {
        // SAFETY: Valid terminated name, no inheritance, no template, overlapped I/O only.
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            // SAFETY: This new client handle has one owner, retained for all transfers.
            return Ok(Stream::new(unsafe { OwnedHandle::from_raw_handle(handle) }));
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error().map(|n| n as u32) {
            Some(ERROR_FILE_NOT_FOUND) => retry(start, timeout)?,
            Some(ERROR_PIPE_BUSY) => {
                let left = timeout.saturating_sub(start.elapsed());
                if left.is_zero() {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                // SAFETY: Same valid name. A zero timeout would select the server default.
                if unsafe { WaitNamedPipeW(name.as_ptr(), millis(left)) } == 0 {
                    let error = io::Error::last_os_error();
                    match error.raw_os_error().map(|n| n as u32) {
                        Some(ERROR_FILE_NOT_FOUND | ERROR_SEM_TIMEOUT) => retry(start, timeout)?,
                        _ => return Err(error),
                    }
                }
            }
            _ => return Err(error),
        }
    }
}

enum Operation<'a> {
    Accept(&'a OwnedHandle),
    Read(&'a mut [u8]),
    Write(&'a [u8]),
}

/// Keep the request, event, pipe and borrowed buffer alive in this frame until
/// terminal completion, even when cancellation races with a successful transfer.
fn transfer(pipe: &OwnedHandle, op: Operation<'_>, timeout: Option<Duration>) -> io::Result<usize> {
    let event = event()?;
    let mut request = OVERLAPPED {
        hEvent: event.as_raw_handle(),
        ..Default::default()
    };
    let pending = &raw mut request;
    let handle = pipe.as_raw_handle();
    let mut waits = [event.as_raw_handle(), ptr::null_mut()];
    let len = |size: usize| size.min(u32::MAX as usize) as u32;
    // SAFETY: The stack request does not move. Read/write buffers stay exclusively
    // borrowed for reads or immutable for writes until the drain below. Each request
    // has its own event. No unwinding or early return while the request is pending.
    let immediate = unsafe {
        match op {
            Operation::Accept(stop) => {
                waits[1] = stop.as_raw_handle();
                ConnectNamedPipe(handle, pending)
            }
            Operation::Read(buf) => ReadFile(
                handle,
                buf.as_mut_ptr(),
                len(buf.len()),
                ptr::null_mut(),
                pending,
            ),
            Operation::Write(buf) => WriteFile(
                handle,
                buf.as_ptr(),
                len(buf.len()),
                ptr::null_mut(),
                pending,
            ),
        }
    };
    let mut interrupted = None;
    let mut cancel_error = None;
    if immediate == 0 {
        let err = io::Error::last_os_error();
        match err.raw_os_error().map(|n| n as u32) {
            Some(ERROR_PIPE_CONNECTED) if !waits[1].is_null() => return Ok(0),
            Some(ERROR_IO_PENDING) => {}
            _ => return Err(err),
        }
        let count = if waits[1].is_null() { 1 } else { 2 };
        let start = Instant::now();
        loop {
            let ms = timeout.map_or(INFINITE, |t| millis(t.saturating_sub(start.elapsed())));
            // SAFETY: Both event owners remain live. Only the initialized prefix is used.
            let result = unsafe { WaitForMultipleObjects(count, waits.as_ptr(), 0, ms) };
            if result == WAIT_OBJECT_0 {
                break;
            }
            if result == WAIT_TIMEOUT && timeout.is_some_and(|t| start.elapsed() < t) {
                continue;
            }
            interrupted = Some(if result == WAIT_TIMEOUT || result == WAIT_OBJECT_0 + 1 {
                io::Error::from(io::ErrorKind::TimedOut)
            } else {
                io::Error::last_os_error()
            });
            // SAFETY: Cancel exactly this request. Even ERROR_NOT_FOUND (completion
            // won the race) goes through GetOverlappedResult(TRUE) below.
            if unsafe { CancelIoEx(handle, pending) } == 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(ERROR_NOT_FOUND as i32) {
                    cancel_error = Some(err);
                }
            }
            break;
        }
    }
    let mut bytes = 0;
    // SAFETY: The live manual-reset event belongs solely to this request. TRUE
    // waits for terminal success/failure before any backing storage is released.
    let done = unsafe { GetOverlappedResult(handle, pending, &mut bytes, 1) };
    if let Some(error) = cancel_error {
        return Err(error);
    }
    if done == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_OPERATION_ABORTED as i32) {
            return Err(interrupted.unwrap_or(error));
        }
        return Err(error);
    }
    if let Some(error) = interrupted
        && error.kind() != io::ErrorKind::TimedOut
    {
        return Err(error);
    }
    Ok(bytes as usize)
}

pub(super) struct Stream {
    pipe: OwnedHandle,
    read: Cell<Option<Duration>>,
    write: Cell<Option<Duration>>,
}

impl Stream {
    fn new(pipe: OwnedHandle) -> Self {
        Self {
            pipe,
            read: Cell::new(None),
            write: Cell::new(None),
        }
    }

    fn set(slot: &Cell<Option<Duration>>, timeout: Option<Duration>) -> io::Result<()> {
        if timeout == Some(Duration::ZERO) {
            return Err(invalid("zero I/O timeout"));
        }
        slot.set(timeout);
        Ok(())
    }

    pub(super) fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        Self::set(&self.read, timeout)
    }

    pub(super) fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        Self::set(&self.write, timeout)
    }
}

pub(super) fn peer_pid(stream: &Stream) -> io::Result<u32> {
    use windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId;
    let mut pid = 0;
    // SAFETY: Live server pipe and a writable u32.
    if unsafe { GetNamedPipeClientProcessId(stream.pipe.as_raw_handle(), &mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(pid)
}

pub(super) fn idle(stream: &Stream) -> io::Result<bool> {
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;
    let mut available = 0;
    // SAFETY: Only the byte count is queried on the owned overlapped pipe.
    if unsafe {
        PeekNamedPipe(
            stream.pipe.as_raw_handle(),
            ptr::null_mut(),
            0,
            ptr::null_mut(),
            &mut available,
            ptr::null_mut(),
        )
    } == 0
    {
        let err = io::Error::last_os_error();
        if matches!(
            err.raw_os_error().map(|v| v as u32),
            Some(ERROR_BROKEN_PIPE | ERROR_NO_DATA)
        ) {
            return Ok(false);
        }
        return Err(err);
    }
    Ok(available == 0)
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        match transfer(&self.pipe, Operation::Read(buf), self.read.get()) {
            Err(err) if err.raw_os_error() == Some(ERROR_BROKEN_PIPE as i32) => Ok(0),
            result => result,
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        transfer(&self.pipe, Operation::Write(buf), self.write.get())
    }

    fn flush(&mut self) -> io::Result<()> {
        // No userspace buffer. FlushFileBuffers would block on the remote reader.
        Ok(())
    }
}
