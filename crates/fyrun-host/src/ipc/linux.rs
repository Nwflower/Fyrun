use super::*;
use std::fs;
use std::net::Shutdown;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;

const POLLIN: i16 = 1;
const AF_UNIX: i32 = 1;
const SOCK_STREAM: i32 = 1;
const SOCK_NONBLOCK: i32 = 0x800;
const SOCK_CLOEXEC: i32 = 0x80000;

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

#[repr(C)]
struct UnixAddress {
    family: u16,
    path: [u8; 108],
}

unsafe extern "C" {
    fn poll(fds: *mut PollFd, count: usize, timeout: i32) -> i32;
    fn socket(domain: i32, kind: i32, protocol: i32) -> i32;
    #[link_name = "connect"]
    fn libc_connect(fd: i32, address: *const UnixAddress, len: u32) -> i32;
}

fn path(address: &IpcAddress) -> io::Result<&Path> {
    let IpcAddress::UnixSocket(path) = address else {
        return Err(invalid("expected a Unix socket"));
    };
    let bytes = path.as_os_str().as_bytes();
    if bytes.is_empty() || bytes.len() >= 108 || bytes.contains(&0) {
        return Err(invalid("invalid Unix socket path"));
    }
    Ok(path)
}

struct SocketFile {
    path: PathBuf,
    identity: (u64, u64),
}

impl Drop for SocketFile {
    fn drop(&mut self) {
        let result = fs::symlink_metadata(&self.path).and_then(|meta| {
            if meta.file_type().is_socket() && (meta.dev(), meta.ino()) == self.identity {
                fs::remove_file(&self.path)?;
            }
            Ok(())
        });
        if let Err(err) = result
            && err.kind() != io::ErrorKind::NotFound
        {
            eprintln!("unlink {:?}: {err}", self.path);
        }
    }
}

pub(super) struct Listener {
    _file: SocketFile,
    listener: UnixListener,
    wake: UnixStream,
    stop: UnixStream,
}

impl Listener {
    pub(super) fn bind(address: &IpcAddress) -> io::Result<Self> {
        let path = path(address)?;
        let absolute = std::path::absolute(path)?;
        let (wake, stop) = UnixStream::pair()?;
        let listener = UnixListener::bind(path)?;
        let metadata = fs::symlink_metadata(&absolute)?;
        if !metadata.file_type().is_socket() {
            return Err(io::Error::other("bound socket pathname replaced"));
        }
        let file = SocketFile {
            path: absolute,
            identity: (metadata.dev(), metadata.ino()),
        };
        listener.set_nonblocking(true)?;
        Ok(Self {
            _file: file,
            listener,
            wake,
            stop,
        })
    }

    pub(super) fn shutdown(&self) -> io::Result<()> {
        // EOF is persistent and wakes any threads in poll without blocking the caller.
        self.stop.shutdown(Shutdown::Write)
    }

    pub(super) fn accept(&self, timeout: Option<Duration>) -> io::Result<Option<Stream>> {
        let start = Instant::now();
        let watch = |fd| PollFd {
            fd,
            events: POLLIN,
            revents: 0,
        };
        let mut fds = [
            watch(self.wake.as_raw_fd()),
            watch(self.listener.as_raw_fd()),
        ];
        loop {
            let ms = timeout.map_or(-1, |t| {
                t.saturating_sub(start.elapsed())
                    .as_nanos()
                    .div_ceil(1_000_000)
                    .min(i32::MAX as u128) as i32
            });
            // SAFETY: Both descriptors remain owned by self, and poll has exclusive
            // access to exactly two initialized Linux pollfd records during the call.
            let count = unsafe { poll(fds.as_mut_ptr(), fds.len(), ms) };
            if count < 0 {
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::Interrupted {
                    return Err(err);
                }
            } else if count > 0 {
                if fds.iter().any(|fd| fd.revents & !POLLIN != 0) {
                    return Err(io::Error::other("listener poll error"));
                }
                if fds[0].revents & POLLIN != 0 {
                    return Ok(None);
                }
                match self.listener.accept() {
                    Ok((stream, _)) => return Ok(Some(stream)),
                    Err(err)
                        if matches!(
                            err.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) => {}
                    Err(err) => return Err(err),
                }
            }
            if timeout.is_some_and(|t| start.elapsed() >= t) {
                return Ok(None);
            }
        }
    }
}

pub(super) type Stream = UnixStream;
pub(super) use super::rights::{idle, peer_pid};

pub(super) fn connect(address: &IpcAddress, timeout: Duration) -> io::Result<Stream> {
    let bytes = path(address)?.as_os_str().as_bytes();
    let mut addr = UnixAddress {
        family: AF_UNIX as u16,
        path: [0; 108],
    };
    addr.path[..bytes.len()].copy_from_slice(bytes);
    let start = Instant::now();
    loop {
        // A blocking UnixStream::connect can hang indefinitely on a filled backlog.
        // SAFETY: Linux AF_UNIX accepts these type flags and protocol zero.
        let fd = unsafe { socket(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: Exactly one owner takes the new AF_UNIX stream fd, including on errors.
        let stream = unsafe { UnixStream::from_raw_fd(fd) };
        // SAFETY: The inline terminated pathname and Linux sockaddr_un cover the
        // family, validated bytes and trailing zero for the duration of connect.
        if unsafe { libc_connect(fd, &addr, (bytes.len() + 3) as u32) } == 0 {
            stream.set_nonblocking(false)?;
            return Ok(stream);
        }
        let err = io::Error::last_os_error();
        match err.kind() {
            io::ErrorKind::NotFound
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::Interrupted => retry(start, timeout)?,
            _ => return Err(err),
        }
    }
}
