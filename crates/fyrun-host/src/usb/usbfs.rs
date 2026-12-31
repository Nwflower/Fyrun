//! Linux x86-64 usbfs UAPI. This fd is never shared with another reaper.
use super::{
    HostUsbError as Error, HostUsbResult as Result, HostUsbSpeed as Speed,
    HostUsbTransfer as Transfer, HostUsbTransport,
};
use std::{
    collections::{BTreeMap, btree_map::Entry},
    ffi::c_void,
    fs::{File, OpenOptions},
    io,
    os::fd::AsRawFd,
    ptr,
    time::{Duration, Instant},
};

const USBDEVFS_CONTROL: u64 = 0xc0185500;
const USBDEVFS_BULK: u64 = 0xc0185502;
const USBDEVFS_SETINTERFACE: u64 = 0x80085504;
const USBDEVFS_SUBMITURB: u64 = 0x8038550a;
const USBDEVFS_DISCARDURB: u64 = 0x550b;
const USBDEVFS_REAPURBNDELAY: u64 = 0x4008550d;
const USBDEVFS_CLAIMINTERFACE: u64 = 0x8004550f;
const USBDEVFS_RELEASEINTERFACE: u64 = 0x80045510;
const USBDEVFS_RESET: u64 = 0x5514;
const USBDEVFS_GET_SPEED: u64 = 0x551f;
unsafe extern "C" {
    fn ioctl(fd: i32, request: u64, ...) -> i32;
}
#[repr(C)]
struct Control {
    setup: [u8; 8],
    timeout: u32,
    data: *mut u8,
}
#[repr(C)]
struct Bulk {
    ep: u32,
    len: u32,
    timeout: u32,
    data: *mut u8,
}
#[repr(C)]
#[derive(Default)]
struct Urb {
    kind: u8,
    ep: u8,
    status: i32,
    flags: u32,
    buffer: usize,
    len: i32,
    actual: i32,
    start: i32,
    packets: i32,
    errors: i32,
    signal: u32,
    context: usize,
}
#[repr(C)]
struct Submission {
    urb: Urb,
    iso: [u32; 3],
}
const _: () = {
    assert!(size_of::<Control>() == 24 && size_of::<Bulk>() == 24);
    assert!(size_of::<Urb>() == 56 && std::mem::offset_of!(Submission, iso) == 56);
};
struct Pending {
    td: Transfer,
    request: Box<Submission>,
    bytes: Vec<u8>,
    done: bool,
}
fn failure(e: io::Error) -> Error {
    match e.raw_os_error() {
        Some(11) => Error::Nak,
        Some(32) => Error::Stall,
        Some(75) => Error::Babble,
        Some(19 | 108) => Error::Disconnected,
        _ => Error::Host(e.to_string()),
    }
}
pub struct UsbFs {
    file: Option<File>,
    speed: Speed,
    interface: u32,
    claimed: bool,
    pending: BTreeMap<u8, Pending>,
}
impl UsbFs {
    pub fn open(bus: u16, device: u8, interface: u8) -> Result<Self> {
        if !(1..=999).contains(&bus) || !(1..=127).contains(&device) {
            return Err(Error::Host("invalid usbfs bus/device".into()));
        }
        let path = format!("/dev/bus/usb/{bus:03}/{device:03}");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|e| Error::Host(format!("{path}: {e}")))?;
        let mut d = Self {
            file: Some(file),
            speed: Speed::Full,
            interface: interface.into(),
            claimed: false,
            pending: BTreeMap::new(),
        };
        d.speed = match d
            .call(USBDEVFS_GET_SPEED, ptr::null_mut())
            .map_err(failure)?
        {
            1 => Speed::Low,
            2 => Speed::Full,
            3 => Speed::High,
            5 | 6 => Speed::Super,
            _ => return Err(Error::Protocol),
        };
        d.hotplug()?;
        Ok(d)
    }
    fn call(&self, request: u64, arg: *mut c_void) -> io::Result<i32> {
        let fd = self
            .file
            .as_ref()
            .ok_or_else(|| io::Error::from_raw_os_error(19))?
            .as_raw_fd();
        // SAFETY: Private callers pair each UAPI request with its repr(C) record,
        // live scalar or null. URBs and buffers stay allocated through reap/close.
        let n = unsafe { ioctl(fd, request, arg) };
        if n < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(n)
        }
    }
    fn interface_op(&mut self, request: u64) -> Result<()> {
        let mut id = self.interface;
        self.call(request, (&raw mut id).cast()).map_err(failure)?;
        Ok(())
    }
    fn reap(&mut self) -> Result<bool> {
        let mut address: *mut Submission = ptr::null_mut();
        match self.call(USBDEVFS_REAPURBNDELAY, (&raw mut address).cast()) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(false),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => Ok(true),
            Err(e) => Err(failure(e)),
            Ok(_) => {
                let p = self
                    .pending
                    .values_mut()
                    .find(|p| ptr::eq(&*p.request, address))
                    .ok_or(Error::Protocol)?;
                p.done = true;
                Ok(true)
            }
        }
    }
    fn wait(&mut self, ep: u8, block: bool) -> Result<()> {
        let start = Instant::now();
        while !self.pending.get(&ep).ok_or(Error::Transaction)?.done {
            if start.elapsed() > Duration::from_secs(1) {
                return Err(Error::Transaction);
            }
            if !self.reap()? {
                if !block {
                    return Err(Error::Nak);
                }
                std::thread::sleep(Duration::from_micros(100));
            }
        }
        Ok(())
    }
    fn discard(&mut self, ep: u8) -> Result<()> {
        let Some(p) = self.pending.get_mut(&ep) else {
            return Ok(());
        };
        if !p.done {
            let address = &raw mut *p.request;
            // EINVAL means completion can already be on the reap list.
            if let Err(e) = self.call(USBDEVFS_DISCARDURB, address.cast())
                && e.raw_os_error() != Some(22)
            {
                return Err(failure(e));
            }
            self.wait(ep, true)?;
        }
        self.pending.remove(&ep);
        Ok(())
    }
    fn periodic(&mut self, t: Transfer, data: &mut [u8]) -> Result<usize> {
        let ep = t.endpoint();
        let iso = matches!(t, Transfer::Isoch(_));
        match self.pending.entry(ep) {
            Entry::Occupied(entry) => {
                let p = entry.get();
                if p.td != t || p.bytes.len() != data.len() {
                    return Err(Error::Transaction);
                }
            }
            Entry::Vacant(entry) => {
                let bytes = if t.input() {
                    vec![0; data.len()]
                } else {
                    data.to_vec()
                };
                let urb = Urb {
                    kind: u8::from(!iso),
                    ep,
                    flags: if iso { 2 } else { 0 },
                    len: data.len() as i32,
                    packets: i32::from(iso),
                    ..Urb::default()
                };
                let request = Box::new(Submission {
                    urb,
                    iso: [data.len() as u32, 0, 0],
                });
                let pending = entry.insert(Pending {
                    td: t,
                    request,
                    bytes,
                    done: false,
                });
                // Derive both kernel addresses from their final owners before submission.
                pending.request.urb.buffer = super::transfer_buffer(&mut pending.bytes) as usize;
                let address = &raw mut *pending.request;
                if let Err(e) = self.call(USBDEVFS_SUBMITURB, address.cast()) {
                    self.pending.remove(&ep);
                    return Err(failure(e));
                }
            }
        }
        if let Err(e) = self.wait(ep, iso) {
            if e != Error::Nak {
                self.discard(ep)?
            }
            return Err(e);
        }
        let p = self.pending.remove(&ep).ok_or(Error::Transaction)?;
        let u = &p.request.urb;
        if u.status < 0 {
            return Err(failure(io::Error::from_raw_os_error(
                u.status.saturating_neg(),
            )));
        }
        if iso && (p.request.iso[2] != 0 || u.errors != 0) {
            return Err(Error::Transaction);
        }
        let n = if iso {
            p.request.iso[1] as usize
        } else {
            u.actual as usize
        };
        if n > data.len() {
            return Err(Error::Babble);
        }
        if t.input() {
            data[..n].copy_from_slice(&p.bytes[..n])
        }
        Ok(n)
    }
}
impl HostUsbTransport for UsbFs {
    fn speed(&self) -> Speed {
        self.speed
    }
    fn hotplug(&mut self) -> Result<()> {
        if !self.claimed {
            self.interface_op(USBDEVFS_CLAIMINTERFACE)?;
            self.claimed = true;
        }
        Ok(())
    }
    fn unplug(&mut self) -> Result<()> {
        self.cancel(None)?;
        if self.claimed {
            self.interface_op(USBDEVFS_RELEASEINTERFACE)?;
            self.claimed = false;
        }
        Ok(())
    }
    fn reset(&mut self) -> Result<()> {
        self.cancel(None)?;
        self.call(USBDEVFS_RESET, ptr::null_mut())
            .map_err(failure)?;
        Ok(())
    }
    fn cancel(&mut self, ep: Option<u8>) -> Result<()> {
        if let Some(ep) = ep {
            return self.discard(ep);
        }
        while let Some(&ep) = self.pending.keys().next() {
            self.discard(ep)?
        }
        Ok(())
    }
    fn transfer(&mut self, t: Transfer, data: &mut [u8]) -> Result<usize> {
        if !self.claimed {
            return Err(Error::Disconnected);
        }
        t.check(data.len())?;
        let result = match t {
            Transfer::Control([0, 5, 0..=127, 0, 0, 0, 0, 0]) => return Ok(0),
            Transfer::Control([0, 9, v, 0, 0, 0, 0, 0]) => {
                let mut config = [0];
                if self.control([128, 8, 0, 0, 0, 0, 1, 0], &mut config)? != 1 || config[0] != v {
                    return Err(Error::Stall);
                }
                return Ok(0);
            }
            Transfer::Control([1, 11, alt, 0, i, 0, 0, 0]) if u32::from(i) == self.interface => {
                self.cancel(None)?;
                let mut args = [self.interface, u32::from(alt)];
                self.call(USBDEVFS_SETINTERFACE, args.as_mut_ptr().cast())
            }
            Transfer::Control([0, 5 | 9, ..] | [1, 11, ..]) => return Err(Error::Stall),
            Transfer::Control(setup) => {
                let mut c = Control {
                    setup,
                    timeout: 1000,
                    data: super::transfer_buffer(data),
                };
                self.call(USBDEVFS_CONTROL, (&raw mut c).cast())
            }
            Transfer::Bulk(ep) => {
                let mut b = Bulk {
                    ep: ep.into(),
                    len: data.len() as u32,
                    timeout: if t.input() { 2 } else { 1000 },
                    data: super::transfer_buffer(data),
                };
                match self.call(USBDEVFS_BULK, (&raw mut b).cast()) {
                    Err(e) if t.input() && e.kind() == io::ErrorKind::TimedOut => {
                        return Err(Error::Nak);
                    }
                    other => other,
                }
            }
            _ => return self.periodic(t, data),
        };
        let n = result.map_err(failure)? as usize;
        if n > data.len() {
            return Err(Error::Babble);
        }
        Ok(n)
    }
}
impl Drop for UsbFs {
    fn drop(&mut self) {
        if let Err(e) = self.unplug() {
            eprintln!("usbfs release: {e}")
        }
        // Close before releasing allocations even on physical disconnect.
        self.file.take();
    }
}
