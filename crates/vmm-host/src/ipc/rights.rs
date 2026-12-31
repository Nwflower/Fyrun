//! Linux x86-64 socket ABI. One descriptor per sendmsg, with a one-byte marker.
use super::*;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd};

const SOL_SOCKET: i32 = 1;
const SO_PEERCRED: i32 = 17;
const SCM_RIGHTS: i32 = 1;
const MSG_CMSG_CLOEXEC: i32 = 0x40000000;
const MSG_CTRUNC: i32 = 8;
const MSG_NOSIGNAL: i32 = 0x4000;
const MSG_PEEK: i32 = 2;
const MSG_DONTWAIT: i32 = 64;

#[repr(C)]
struct IoVec {
    data: *mut u8,
    len: usize,
}
#[repr(C)]
struct Header {
    len: usize,
    level: i32,
    kind: i32,
}
#[repr(C)]
struct Rights<const N: usize> {
    header: Header,
    fds: [i32; N],
}
const CMSG_LEN: usize = size_of::<Header>() + size_of::<i32>();
const CMSG_SPACE: usize = CMSG_LEN.next_multiple_of(size_of::<usize>());

// Leave room for credentials followed by rights, or multiple descriptors.
#[repr(align(8))]
struct Ancillary([u8; 64]);

impl Ancillary {
    /// # Safety
    /// Call exactly once on a fresh successful recvmsg buffer. The kernel
    /// installed a distinct owned descriptor for each SCM_RIGHTS payload word.
    unsafe fn take_rights(&self, len: usize) -> (Vec<Resource>, bool) {
        let mut bytes = &self.0[..len.min(self.0.len())];
        let mut owned = Vec::new();
        let mut single = len == CMSG_SPACE;
        while bytes.len() >= size_of::<Header>() {
            // SAFETY: A complete native header is available. All field bit patterns are valid.
            let header = unsafe { bytes.as_ptr().cast::<Header>().read_unaligned() };
            if header.len < size_of::<Header>() {
                single = false;
                break;
            }
            let end = header.len.min(bytes.len());
            if header.level == SOL_SOCKET && header.kind == SCM_RIGHTS {
                let data = &bytes[size_of::<Header>()..end];
                for word in data.as_chunks::<4>().0 {
                    let raw = i32::from_ne_bytes(*word);
                    if raw >= 0 {
                        // SAFETY: Each complete kernel-supplied fd is visited once.
                        owned.push(unsafe { Resource::from_raw_fd(raw) });
                    }
                }
                single &= header.len == CMSG_LEN;
            } else {
                // Unexpected metadata may precede a valid descriptor. Keep scanning.
                single = false;
            }
            let next = end.next_multiple_of(size_of::<usize>());
            bytes = &bytes[next.min(bytes.len())..];
        }
        (owned, single)
    }
}

#[repr(C)]
struct Message {
    name: *mut u8,
    name_len: u32,
    iov: *mut IoVec,
    iov_len: usize,
    control: *mut u8,
    control_len: usize,
    flags: i32,
}
impl Message {
    fn new<T>(iov: &mut IoVec, control: &mut T) -> Self {
        Self {
            name: std::ptr::null_mut(),
            name_len: 0,
            iov,
            iov_len: 1,
            control: std::ptr::from_mut(control).cast(),
            control_len: size_of::<T>(),
            flags: 0,
        }
    }
}
unsafe extern "C" {
    fn getsockopt(fd: i32, level: i32, option: i32, data: *mut i32, len: *mut u32) -> i32;
    fn sendmsg(fd: i32, msg: *const Message, flags: i32) -> isize;
    fn recvmsg(fd: i32, msg: *mut Message, flags: i32) -> isize;
    fn recv(fd: i32, data: *mut u8, len: usize, flags: i32) -> isize;
}

pub(super) fn peer_pid(stream: &os::Stream) -> io::Result<u32> {
    let mut cred = [0i32; 3];
    let mut len = size_of_val(&cred) as u32;
    // SAFETY: ucred contains pid, uid, gid, each 32 bits on Linux x86-64.
    if unsafe {
        getsockopt(
            stream.as_raw_fd(),
            SOL_SOCKET,
            SO_PEERCRED,
            cred.as_mut_ptr(),
            &mut len,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    if len != 12 || cred[0] <= 0 {
        return Err(invalid("invalid peer credentials"));
    }
    Ok(cred[0] as u32)
}

pub(super) fn idle(stream: &os::Stream) -> io::Result<bool> {
    let mut byte = 0;
    // SAFETY: One writable byte and a live socket. EOF or unexpected data ends idle.
    if unsafe { recv(stream.as_raw_fd(), &mut byte, 1, MSG_PEEK | MSG_DONTWAIT) } >= 0 {
        return Ok(false);
    }
    let err = io::Error::last_os_error();
    if err.kind() == io::ErrorKind::WouldBlock {
        Ok(true)
    } else {
        Err(err)
    }
}

impl IpcStream {
    pub fn send_fd(
        &mut self,
        child: &crate::ContainedProcess,
        source: BorrowedFd<'_>,
    ) -> io::Result<()> {
        self.verify_peer(child)?;
        let mut marker = 1;
        let mut iov = IoVec {
            data: &mut marker,
            len: 1,
        };
        let mut control = Rights {
            header: Header {
                len: CMSG_LEN,
                level: SOL_SOCKET,
                kind: SCM_RIGHTS,
            },
            fds: [source.as_raw_fd()],
        };
        let mut msg = Message::new(&mut iov, &mut control);
        msg.control_len = CMSG_LEN;
        // SAFETY: All pointers and both descriptors remain live for sendmsg.
        if unsafe { sendmsg(self.0.as_raw_fd(), &msg, MSG_NOSIGNAL) } != 1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn receive_fd(&mut self) -> io::Result<Resource> {
        let mut marker = 0;
        let mut iov = IoVec {
            data: &mut marker,
            len: 1,
        };
        let mut control = Ancillary([0xff; 64]);
        let mut msg = Message::new(&mut iov, &mut control);
        // SAFETY: Writable iovec and aligned control storage remain live for recvmsg.
        let n = unsafe { recvmsg(self.0.as_raw_fd(), &mut msg, MSG_CMSG_CLOEXEC) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: First and only ownership pass after a successful recvmsg.
        // Acquire every installed descriptor before any protocol rejection.
        let (mut owned, single) = unsafe { control.take_rights(msg.control_len) };
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if msg.flags & MSG_CTRUNC != 0 || !single || owned.len() != 1 || marker != 1 {
            return Err(invalid("invalid SCM_RIGHTS transfer"));
        }
        owned
            .pop()
            .ok_or_else(|| invalid("missing SCM_RIGHTS descriptor"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    fn rejected<const N: usize>(mut marker: u8, credentials: bool) {
        let (sender, receiver) = UnixStream::pair().unwrap();
        if credentials {
            const SO_PASSCRED: i32 = 16;
            unsafe extern "C" {
                fn setsockopt(fd: i32, level: i32, option: i32, data: *const i32, len: u32) -> i32;
            }
            // SAFETY: A live socket and one initialized int for SO_PASSCRED.
            let rc = unsafe { setsockopt(receiver.as_raw_fd(), SOL_SOCKET, SO_PASSCRED, &1, 4) };
            assert_eq!(rc, 0);
        }
        let (source, mut probe) = UnixStream::pair().unwrap();
        probe.set_nonblocking(true).unwrap();
        let mut iov = IoVec {
            data: &mut marker,
            len: 1,
        };
        let len = size_of::<Header>() + N * size_of::<i32>();
        let mut control = Rights {
            header: Header {
                len,
                level: SOL_SOCKET,
                kind: SCM_RIGHTS,
            },
            fds: [source.as_raw_fd(); N],
        };
        let mut msg = Message::new(&mut iov, &mut control);
        msg.control_len = len;
        // SAFETY: The sender, source and all message storage are live through sendmsg.
        assert_eq!(
            unsafe { sendmsg(sender.as_raw_fd(), &msg, MSG_NOSIGNAL) },
            1
        );
        drop(source);
        let mut stream = IpcStream(receiver);
        assert_eq!(
            stream.receive_fd().unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        // Only the transferred copies could keep this socket alive. A single
        // leak yields WouldBlock instead of EOF, regardless of parallel tests.
        assert_eq!(probe.read(&mut [0]).unwrap(), 0);
    }

    #[test]
    fn rejected_rights_close_every_received_fd() {
        rejected::<1>(0, false); // invalid payload
        rejected::<2>(1, false); // two fds fitting in one aligned CMSG_SPACE
        rejected::<16>(1, false); // truncated rights
        rejected::<1>(1, true); // unexpected SCM_CREDENTIALS before SCM_RIGHTS
    }
}
