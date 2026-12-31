use super::*;
use std::os::windows::io::{AsRawHandle, BorrowedHandle, OwnedHandle};
use std::ptr::null_mut;
use windows_sys::Win32::{
    Foundation::{ERROR_BROKEN_PIPE, ERROR_PIPE_NOT_CONNECTED, INVALID_HANDLE_VALUE},
    Storage::FileSystem::{FILE_TYPE_DISK, FILE_TYPE_PIPE, GetFileType, ReadFile, WriteFile},
    System::{
        Console::{GetStdHandle, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE},
        Pipes::{PIPE_NOWAIT, PIPE_WAIT, PeekNamedPipe, SetNamedPipeHandleState},
    },
};

fn standard(which: u32) -> io::Result<OwnedHandle> {
    // SAFETY: GetStdHandle borrows the process standard handle. Duplicate it
    // immediately so the transport never takes ownership of the original.
    unsafe {
        let raw = GetStdHandle(which);
        if raw.is_null() || raw == INVALID_HANDLE_VALUE {
            return Err(invalid("missing redirected standard handle"));
        }
        BorrowedHandle::borrow_raw(raw).try_clone_to_owned()
    }
}
fn pipe(h: &OwnedHandle) -> io::Result<bool> {
    // SAFETY: h owns the handle throughout the query.
    match unsafe { GetFileType(h.as_raw_handle()) } {
        FILE_TYPE_PIPE => Ok(true),
        FILE_TYPE_DISK => Ok(false),
        _ => Err(invalid("control stdio requires pipes or regular files")),
    }
}
fn mode(h: &OwnedHandle, flags: u32) -> io::Result<()> {
    // SAFETY: The live output pipe receives only a wait-mode value.
    if unsafe { SetNamedPipeHandleState(h.as_raw_handle(), &flags, null_mut(), null_mut()) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
/// Exclusive redirected byte streams. Empty pipes yield WouldBlock, closed input yields EOF.
pub struct StdioTransport {
    input: OwnedHandle,
    output: OwnedHandle,
    peek: bool,
    nowait: bool,
}
impl StdioTransport {
    pub fn open() -> io::Result<Self> {
        Self::new(standard(STD_INPUT_HANDLE)?, standard(STD_OUTPUT_HANDLE)?)
    }
    pub fn from_pipes(input: io::PipeReader, output: io::PipeWriter) -> io::Result<Self> {
        Self::new(input.into(), output.into())
    }
    pub fn from_files(input: std::fs::File, output: std::fs::File) -> io::Result<Self> {
        Self::new(input.into(), output.into())
    }
    fn new(input: OwnedHandle, output: OwnedHandle) -> io::Result<Self> {
        let peek = pipe(&input)?;
        let nowait = pipe(&output)?;
        if nowait {
            mode(&output, PIPE_NOWAIT)?;
        }
        Ok(Self {
            input,
            output,
            peek,
            nowait,
        })
    }
}
impl Drop for StdioTransport {
    fn drop(&mut self) {
        if self.nowait
            && let Err(e) = mode(&self.output, PIPE_WAIT)
        {
            eprintln!("restore stdout pipe wait mode: {e}");
        }
    }
}
fn read_error() -> io::Result<usize> {
    let e = io::Error::last_os_error();
    match e.raw_os_error().map(|v| v as u32) {
        Some(ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED) => Ok(0),
        _ => Err(e),
    }
}
impl Read for StdioTransport {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let handle = self.input.as_raw_handle();
        let mut n = buf.len().min(u32::MAX as usize) as u32;
        if self.peek {
            let mut available = 0;
            // SAFETY: Query only the byte count on our live, single-reader pipe.
            if unsafe {
                PeekNamedPipe(
                    handle,
                    null_mut(),
                    0,
                    null_mut(),
                    &mut available,
                    null_mut(),
                )
            } == 0
            {
                return read_error();
            }
            if available == 0 {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            n = n.min(available);
        }
        let mut got = 0;
        // SAFETY: Synchronous read into at most buf.len() writable bytes.
        if unsafe { ReadFile(handle, buf.as_mut_ptr(), n, &mut got, null_mut()) } == 0 {
            return read_error();
        }
        Ok(got as usize)
    }
}
impl Write for StdioTransport {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut sent = 0;
        let n = buf.len().min(u32::MAX as usize) as u32;
        // SAFETY: Synchronous write from a live slice. Pipe mode forbids waiting for quota.
        if unsafe {
            WriteFile(
                self.output.as_raw_handle(),
                buf.as_ptr(),
                n,
                &mut sent,
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        if n != 0 && sent == 0 && self.nowait {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        Ok(sent as usize)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    } // No userspace buffering.
}
