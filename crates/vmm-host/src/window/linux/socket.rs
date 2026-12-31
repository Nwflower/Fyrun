//! A full AF_UNIX listen queue can block even a local connect indefinitely.
use std::io;
use std::os::fd::FromRawFd;
use std::os::unix::net::UnixStream;

#[repr(C)]
struct Address {
    family: u16,
    path: [u8; 108],
}

// SAFETY: Linux x86-64 sockaddr_un and socklen_t.
unsafe extern "C" {
    fn socket(domain: i32, kind: i32, protocol: i32) -> i32;
    fn connect(fd: i32, addr: *const Address, len: u32) -> i32;
}

pub fn open(name: &[u8], abstract_name: bool) -> io::Result<UnixStream> {
    let mut address = Address {
        family: 1,
        path: [0; 108],
    };
    if name.is_empty() || name.len() >= address.path.len() || name.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid display socket path",
        ));
    }
    let start = usize::from(abstract_name);
    address.path[start..start + name.len()].copy_from_slice(name);
    // SAFETY: Linux AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK.
    let fd = unsafe { socket(1, 1 | 0x80000 | 0x800, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: Newly allocated socket, transferred to its sole owner before any fallible operations.
    let socket = unsafe { UnixStream::from_raw_fd(fd) };
    // SAFETY: Length includes the family and exactly one leading or trailing NUL.
    if unsafe { connect(fd, &address, name.len() as u32 + 3) } < 0 {
        return Err(io::Error::last_os_error());
    }
    socket.set_nonblocking(false)?;
    Ok(socket)
}

/// Avoid entering XOpenDisplay with an already saturated local socket. Let Xlib
/// resolve remote addresses, authentication, and transport-specific syntax.
pub fn local_x11_busy() -> io::Result<bool> {
    let Ok(display) = std::env::var("DISPLAY") else {
        return Ok(false);
    };
    let Some(local) = display.strip_prefix(':') else {
        return Ok(false);
    };
    let Some(number) = local.split('.').next().and_then(|s| s.parse::<u16>().ok()) else {
        return Ok(false);
    };
    let path = format!("/tmp/.X11-unix/X{number}");
    for abstract_name in [true, false] {
        match open(path.as_bytes(), abstract_name) {
            Ok(_) => return Ok(false),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(true),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound
                        | io::ErrorKind::ConnectionRefused
                        | io::ErrorKind::PermissionDenied
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(false)
}
