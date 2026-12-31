use super::*;
use std::{
    fs::File,
    os::fd::{AsFd, AsRawFd, OwnedFd},
};
const F_GETFL: i32 = 3;
const F_SETFL: i32 = 4;
const O_NONBLOCK: i32 = 0x800;
#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}
// SAFETY: Linux libc ABI, with repr(C) pollfd, unsigned long nfds_t and variadic fcntl.
unsafe extern "C" {
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    fn poll(fds: *mut PollFd, n: usize, ms: i32) -> i32;
}
struct End {
    file: File,
    flags: i32,
}
impl End {
    fn new(fd: OwnedFd) -> io::Result<Self> {
        let raw = fd.as_raw_fd();
        // SAFETY: Both calls use the live descriptor with Linux integer status flags.
        let flags = unsafe { fcntl(raw, F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        let end = Self {
            file: fd.into(),
            flags,
        };
        end.set(flags | O_NONBLOCK)?;
        Ok(end)
    }
    fn set(&self, flags: i32) -> io::Result<()> {
        // SAFETY: F_SETFL takes an integer, file owns the fd.
        if unsafe { fcntl(self.file.as_raw_fd(), F_SETFL, flags) } < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
    fn ready(&self, events: i16) -> io::Result<()> {
        let mut fd = PollFd {
            fd: self.file.as_raw_fd(),
            events,
            revents: 0,
        };
        // SAFETY: one writable pollfd, zero timeout. Read/write resolves HUP or ERR.
        match unsafe { poll(&mut fd, 1, 0) } {
            -1 => Err(io::Error::last_os_error()),
            0 => Err(io::ErrorKind::WouldBlock.into()),
            _ => Ok(()),
        }
    }
}
impl Drop for End {
    fn drop(&mut self) {
        if let Err(e) = self.set(self.flags) {
            eprintln!("restore stdio flags: {e}");
        }
    }
}
/// Exclusive byte streams. Restore process file status flags when the owner exits.
pub struct StdioTransport {
    input: End,
    output: End,
}
impl StdioTransport {
    pub fn open() -> io::Result<Self> {
        Self::new(
            io::stdin().as_fd().try_clone_to_owned()?,
            io::stdout().as_fd().try_clone_to_owned()?,
        )
    }
    pub fn from_pipes(input: io::PipeReader, output: io::PipeWriter) -> io::Result<Self> {
        Self::new(input.into(), output.into())
    }
    pub fn from_files(input: File, output: File) -> io::Result<Self> {
        Self::new(input.into(), output.into())
    }
    fn new(input: OwnedFd, output: OwnedFd) -> io::Result<Self> {
        Ok(Self {
            input: End::new(input)?,
            output: End::new(output)?,
        })
    }
}
impl Read for StdioTransport {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.input.ready(1)?;
        self.input.file.read(buf)
    }
}
impl Write for StdioTransport {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.output.ready(4)?;
        self.output.file.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.output.file.flush()
    }
}
