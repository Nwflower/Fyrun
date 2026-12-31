use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;

// Linux x86_64 UAPI. ifreq contains a 16-byte name and a 24-byte union.
#[repr(C, align(8))]
struct IfReq {
    name: [u8; 16],
    flags: i16,
    padding: [u8; 22],
}

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

// SAFETY: These declarations match the x86_64 Linux libc ABI.
unsafe extern "C" {
    fn if_nametoindex(name: *const u8) -> u32;
    fn ioctl(fd: i32, request: u64, ...) -> i32;
    fn poll(fds: *mut PollFd, count: usize, timeout: i32) -> i32;
}

const TUNSETIFF: u64 = 0x400454ca;
const IFF_TAP: i16 = 2;
const IFF_NO_PI: i16 = 0x1000;
const O_NONBLOCK: i32 = 0x800;
const POLLIN: i16 = 1;
const POLLOUT: i16 = 4;

pub(super) fn valid(name: &str) -> bool {
    (1..16).contains(&name.len())
        && !matches!(name, "." | "..")
        && !name.contains(['\0', '/', ':', '%'])
        && !name.contains(char::is_whitespace)
}

pub(super) struct Tap(File);

impl Tap {
    pub fn open(name: &str) -> io::Result<Self> {
        let mut req = IfReq {
            name: [0; 16],
            flags: IFF_TAP | IFF_NO_PI,
            padding: [0; 22],
        };
        req.name[..name.len()].copy_from_slice(name.as_bytes());
        // SAFETY: The validated interface name fits with a trailing NUL.
        if unsafe { if_nametoindex(req.name.as_ptr()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(O_NONBLOCK)
            .open("/dev/net/tun")
            .map_err(|e| io::Error::new(e.kind(), format!("/dev/net/tun: {e}")))?;
        // SAFETY: The descriptor stays open and the kernel may update this
        // initialized, correctly aligned ifreq only during the ioctl.
        if unsafe { ioctl(file.as_raw_fd(), TUNSETIFF, &raw mut req) } < 0 {
            let e = io::Error::last_os_error();
            return Err(io::Error::new(
                e.kind(),
                format!("TUNSETIFF (check TAP owner or CAP_NET_ADMIN): {e}"),
            ));
        }
        Ok(Self(file))
    }

    fn ready(
        &self,
        events: i16,
        timeout: i32,
        wake: Option<&crate::HostEvent>,
    ) -> io::Result<bool> {
        let signal = match wake.map(crate::HostEvent::notifier_handle) {
            Some(vmm_contracts::NotifierHandle::LinuxEventFd(fd)) => fd,
            None => -1,
            _ => return Err(io::Error::other("invalid TAP wake descriptor")),
        };
        let mut fds = [
            PollFd {
                fd: self.0.as_raw_fd(),
                events,
                revents: 0,
            },
            PollFd {
                fd: signal,
                events: POLLIN,
                revents: 0,
            },
        ];
        crate::retry::interrupted(|| {
            // SAFETY: Both descriptors are borrowed, or negative for an unused slot.
            if unsafe { poll(fds.as_mut_ptr(), fds.len(), timeout) } < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        })?;
        for fd in &fds {
            if fd.revents & !fd.events != 0 {
                return Err(io::Error::other(format!(
                    "TAP poll flags {:#x}",
                    fd.revents
                )));
            }
        }
        if fds[1].revents != 0
            && let Some(wake) = wake
        {
            wake.try_wait()
                .map_err(|e| io::Error::other(e.to_string()))?;
        }
        Ok(fds[0].revents & events != 0)
    }

    pub fn read(
        &mut self,
        buf: &mut [u8],
        wait: bool,
        wake: &crate::HostEvent,
    ) -> io::Result<Option<usize>> {
        if !self.ready(POLLIN, if wait { 1000 } else { 0 }, Some(wake))? {
            return Ok(None);
        }
        match crate::retry::interrupted(|| self.0.read(buf)) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
            result => result.map(Some),
        }
    }

    pub fn write(&mut self, frame: &[u8]) -> io::Result<usize> {
        match crate::retry::interrupted(|| self.0.write(frame)) {
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock && self.ready(POLLOUT, 100, None)? =>
            {
                crate::retry::interrupted(|| self.0.write(frame))
            }
            result => result,
        }
    }
}
