//! Linux x86-64 post-fork supervisor. No heap, logging, Rust destructors or
//! inherited locks. Never reap a PID until after sending its final signal.
use std::ffi::{c_char, c_long};
use std::io;

const SIGKILL: i32 = 9;
const EINTR: i32 = 4;
const ECHILD: i32 = 10;
const ESRCH: i32 = 3;
const SYS_FORK: c_long = 57;
const SYS_PIDFD_OPEN: c_long = 434;
const SYS_CLOSE_RANGE: c_long = 436;
const PR_SET_CHILD_SUBREAPER: i32 = 36;

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

// SAFETY: Linux LP64 libc ABI. The variadic calls below use only scalar arguments.
unsafe extern "C" {
    fn syscall(number: c_long, ...) -> c_long;
    fn prctl(option: i32, ...) -> i32;
    fn setsid() -> i32;
    fn close(fd: i32) -> i32;
    fn getrlimit(resource: u32, limits: *mut u64) -> i32;
    fn signal(sig: i32, handler: usize) -> usize;
    fn dup2(from: i32, to: i32) -> i32;
    fn open(path: *const c_char, flags: i32, ...) -> i32;
    fn read(fd: i32, buf: *mut std::ffi::c_void, len: usize) -> isize;
    fn send(fd: i32, buf: *const i32, len: usize, flags: i32) -> isize;
    fn lseek(fd: i32, offset: i64, whence: i32) -> i64;
    fn kill(pid: i32, sig: i32) -> i32;
    fn poll(fds: *mut PollFd, n: usize, timeout: i32) -> i32;
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    fn waitid(which: i32, id: u32, info: *mut u64, options: i32) -> i32;
    fn _exit(status: i32) -> !;
}

fn errno() -> i32 {
    io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

pub(super) fn start(control: i32) -> io::Result<()> {
    // SAFETY: In the pre-exec child only. Establish adoption and normal zombie
    // retention before fork. The job does not inherit the subreaper attribute.
    unsafe {
        // Detach the supervisor too, so a terminal hangup cannot orphan the job.
        if setsid() < 0
            || prctl(PR_SET_CHILD_SUBREAPER, 1usize, 0usize, 0usize, 0usize) < 0
            || signal(17, 0) == usize::MAX
        {
            return Err(io::Error::last_os_error());
        }
        let children = open(c"/proc/thread-self/children".as_ptr(), 0x80000);
        if children < 0 {
            return Err(io::Error::last_os_error());
        }
        let root = syscall(SYS_FORK) as i32;
        if root < 0 {
            return Err(io::Error::last_os_error());
        }
        if root == 0 {
            if setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            return Ok(());
        }
        // The supervisor must release every inherited writer (including
        // Command's exec-error pipe), or spawn/capture can hang forever.
        if dup2(control, 0) < 0 || dup2(children, 1) < 0 || !close_inherited() {
            let mut status = 0;
            if terminate(root) && wait(root, &mut status, 0) == root {
                _exit(120);
            }
            _exit(122);
        }
        let ready = report(root) && monitor(root);
        // Root is still waitable (WNOWAIT), pinning both PID and group.
        let group = terminate(-root);
        let leader = terminate(root);
        let mut status = 0;
        let reaped = wait(root, &mut status, 0) == root;
        let drained = drain();
        if !ready || !group || !leader || !reaped || !drained || !report(status) {
            _exit(121);
        }
        _exit(0);
    }
}

fn close_inherited() -> bool {
    // SAFETY: The supervisor has already preserved the only two required
    // descriptors in slots 0 and 1. No other thread shares its fd table.
    unsafe {
        if syscall(SYS_CLOSE_RANGE, 2u32, u32::MAX, 0u32) == 0 {
            return true;
        }
        // Linux before 5.9 lacks close_range. Use the hard RLIMIT_NOFILE.
        let mut limits = [0u64; 2];
        if getrlimit(7, limits.as_mut_ptr()) < 0 {
            return false;
        }
        for fd in 2..limits[1].min(i32::MAX as u64) as i32 {
            // Linux releases the fd even on EINTR. Holes report EBADF.
            if close(fd) < 0 && !matches!(errno(), 9 | EINTR) {
                return false;
            }
        }
        true
    }
}

fn report(value: i32) -> bool {
    loop {
        // SAFETY: fd 0 is the private stream. MSG_NOSIGNAL handles owner exit.
        let rc = unsafe { send(0, &value, 4, 0x4000) };
        if rc >= 0 || errno() != EINTR {
            return rc == 4;
        }
    }
}

fn monitor(root: i32) -> bool {
    // SAFETY: pidfd is only used for polling and closed by _exit.
    let fd = unsafe { syscall(SYS_PIDFD_OPEN, root, 0u32) } as i32;
    let mut fds = [
        PollFd {
            fd: 0,
            events: 1,
            revents: 0,
        },
        PollFd {
            fd,
            events: 1,
            revents: 0,
        },
    ];
    loop {
        if fd < 0 {
            let mut info = [0u64; 16];
            // SAFETY: Aligned 128-byte siginfo_t. P_PID, WEXITED|WNOHANG|WNOWAIT.
            let rc = unsafe { waitid(1, root as u32, info.as_mut_ptr(), 0x01000005) };
            if rc < 0 {
                if errno() == EINTR {
                    continue;
                }
                return false;
            }
            if info[2] as i32 == root {
                return true;
            }
        }
        // SAFETY: The two initialized slots stay live until poll returns.
        let n = unsafe { poll(fds.as_mut_ptr(), 2, if fd < 0 { 50 } else { -1 }) };
        if n > 0 {
            return true;
        }
        if n < 0 && errno() != EINTR {
            return false;
        }
    }
}

fn terminate(pid: i32) -> bool {
    // SAFETY: Only an unreaped child or the unreaped session leader's group.
    unsafe { kill(pid, SIGKILL) == 0 || errno() == ESRCH }
}

fn wait(pid: i32, status: &mut i32, options: i32) -> i32 {
    loop {
        // SAFETY: Writable status and only children of this private supervisor.
        let rc = unsafe { waitpid(pid, status, options) };
        if rc >= 0 || errno() != EINTR {
            return rc;
        }
    }
}

fn drain() -> bool {
    let mut status = 0;
    loop {
        // Reaping a parent may expose another generation, even after setsid.
        match wait(-1, &mut status, 1) {
            -1 => return errno() == ECHILD,
            0 => {}
            _ => continue,
        }
        // Only the first entry is needed. Rewind after every reap, since
        // /proc children enumeration is not a snapshot across concurrent exits.
        let mut buf = [0u8; 32];
        // SAFETY: fd 1 is our own task's children file, buf is writable.
        let n = unsafe {
            if lseek(1, 0, 0) < 0 {
                return false;
            }
            read(1, buf.as_mut_ptr().cast(), buf.len())
        };
        if n < 0 {
            if errno() == EINTR {
                continue;
            }
            return false;
        }
        let mut pid = 0i32;
        for &b in &buf {
            if !b.is_ascii_digit() {
                break;
            }
            pid = pid.saturating_mul(10).saturating_add(i32::from(b - b'0'));
        }
        if pid <= 0 {
            continue;
        }
        // waitpid verifies direct parentage in the kernel. Nobody else can
        // reap this child, so PID reuse is impossible until our blocking wait.
        match wait(pid, &mut status, 1) {
            0 => {
                if !terminate(pid) || wait(pid, &mut status, 0) != pid {
                    return false;
                }
            }
            -1 if errno() != ECHILD => return false,
            _ => {}
        }
    }
}
