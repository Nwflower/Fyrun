//! WinUSB interface owner. The OS owns the device address and configuration.
//! Never send a guest SET_ADDRESS to the physical bus.
use super::{
    HostUsbError as Error, HostUsbResult as Result, HostUsbSpeed as Speed,
    HostUsbTransfer as Transfer, HostUsbTransport,
};
use crate::{HostLibrary, win32::wide};
use std::{
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr,
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_IO_PENDING, ERROR_NOT_FOUND, ERROR_OPERATION_ABORTED, GENERIC_READ, GENERIC_WRITE,
        HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Storage::FileSystem::{
        CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    },
    System::{
        IO::{CancelIoEx, OVERLAPPED},
        Threading::{CreateEventW, WaitForSingleObject},
    },
};

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct Setup([u8; 8]);
type Pipe = unsafe extern "system" fn(HANDLE, u8) -> i32;
type Io = unsafe extern "system" fn(HANDLE, u8, *mut u8, u32, *mut u32, *mut OVERLAPPED) -> i32;
type Control =
    unsafe extern "system" fn(HANDLE, Setup, *mut u8, u32, *mut u32, *mut OVERLAPPED) -> i32;
#[derive(Default)]
#[repr(C)]
struct PipeInfo {
    kind: u32,
    id: u8,
    packet: u16,
    interval: u8,
    bytes: u32,
}

struct Api {
    init: unsafe extern "system" fn(HANDLE, *mut HANDLE) -> i32,
    free: unsafe extern "system" fn(HANDLE) -> i32,
    query: unsafe extern "system" fn(HANDLE, u32, *mut u32, HANDLE) -> i32,
    control: Control,
    read: Io,
    write: Io,
    abort: Pipe,
    reset: Pipe,
    alt: Pipe,
    result: unsafe extern "system" fn(HANDLE, *mut OVERLAPPED, *mut u32, i32) -> i32,
    settings: unsafe extern "system" fn(HANDLE, u8, *mut u8) -> i32,
    info: unsafe extern "system" fn(HANDLE, u8, u8, *mut PipeInfo) -> i32,
    register: unsafe extern "system" fn(HANDLE, u8, *mut u8, u32, *mut HANDLE) -> i32,
    unregister: unsafe extern "system" fn(HANDLE) -> i32,
    iso_in: unsafe extern "system" fn(
        HANDLE,
        u32,
        u32,
        i32,
        u32,
        *mut [u32; 3],
        *mut OVERLAPPED,
    ) -> i32,
    iso_out: unsafe extern "system" fn(HANDLE, u32, u32, i32, *mut OVERLAPPED) -> i32,
    _library: HostLibrary,
}
impl Api {
    fn load() -> Result<Self> {
        let lib = HostLibrary::open("winusb.dll")?;
        // SAFETY: Signatures match winusb.h on x64. The library is retained
        // until after Free and no function pointer escapes this private table.
        unsafe {
            Ok(Self {
                init: lib.symbol("WinUsb_Initialize")?,
                free: lib.symbol("WinUsb_Free")?,
                query: lib.symbol("WinUsb_QueryDeviceInformation")?,
                control: lib.symbol("WinUsb_ControlTransfer")?,
                read: lib.symbol("WinUsb_ReadPipe")?,
                write: lib.symbol("WinUsb_WritePipe")?,
                abort: lib.symbol("WinUsb_AbortPipe")?,
                reset: lib.symbol("WinUsb_ResetPipe")?,
                alt: lib.symbol("WinUsb_SetCurrentAlternateSetting")?,
                result: lib.symbol("WinUsb_GetOverlappedResult")?,
                settings: lib.symbol("WinUsb_QueryInterfaceSettings")?,
                info: lib.symbol("WinUsb_QueryPipeEx")?,
                register: lib.symbol("WinUsb_RegisterIsochBuffer")?,
                unregister: lib.symbol("WinUsb_UnregisterIsochBuffer")?,
                iso_in: lib.symbol("WinUsb_ReadIsochPipeAsap")?,
                iso_out: lib.symbol("WinUsb_WriteIsochPipeAsap")?,
                _library: lib,
            })
        }
    }
}
fn check(ok: i32) -> Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error().into())
    } else {
        Ok(())
    }
}
pub struct WinUsb {
    api: Api,
    file: OwnedHandle,
    interface: HANDLE,
    speed: Speed,
    alternate: u8,
    attached: bool,
}
// SAFETY: WinUSB handles are process-wide and all IO is drained before moving.
unsafe impl Send for WinUsb {}
// SAFETY: Shared callers can only read cached speed. All public IO needs &mut.
unsafe impl Sync for WinUsb {}

impl WinUsb {
    pub fn open(path: &str) -> Result<Self> {
        if !path.starts_with(r"\\?\") {
            return Err(Error::Host("expected a device interface path".into()));
        }
        let path = wide(path.as_ref())?;
        let api = Api::load()?;
        // SAFETY: Terminated path, null optional arguments, OPEN_EXISTING only.
        let raw = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        };
        if raw == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error().into());
        }
        // SAFETY: Freshly opened valid handle, unique owner.
        let file = unsafe { OwnedHandle::from_raw_handle(raw) };
        let mut interface = ptr::null_mut();
        // SAFETY: Live overlapped file and writable interface output slot.
        check(unsafe { (api.init)(raw, &mut interface) })?;
        let mut dev = Self {
            api,
            file,
            interface,
            speed: Speed::Full,
            alternate: 0,
            attached: true,
        };
        let mut code = 0u8;
        let mut len = 1;
        // SAFETY: DEVICE_SPEED writes a byte into this live buffer.
        check(unsafe { (dev.api.query)(interface, 1, &mut len, (&raw mut code).cast()) })?;
        dev.speed = match (len, code) {
            (1, 1) => Speed::Low,
            (1, 2) => Speed::Full,
            (1, 3) => Speed::High,
            (1, 4) => Speed::Super,
            _ => return Err(Error::Protocol),
        };
        Ok(dev)
    }
    fn pipes(&self) -> Result<(u8, Vec<PipeInfo>)> {
        let mut desc = [0; 9];
        // SAFETY: USB_INTERFACE_DESCRIPTOR has nine octets, including bNumEndpoints.
        check(unsafe { (self.api.settings)(self.interface, self.alternate, desc.as_mut_ptr()) })?;
        let mut pipes = Vec::new();
        for i in 0..desc[4] {
            let mut p = PipeInfo::default();
            // SAFETY: p has the x64 WINUSB_PIPE_INFORMATION_EX layout.
            check(unsafe { (self.api.info)(self.interface, self.alternate, i, &mut p) })?;
            pipes.push(p);
        }
        Ok((desc[2], pipes))
    }
    fn finish(&self, ok: i32, ov: *mut OVERLAPPED, event: HANDLE, timeout: u32) -> Result<usize> {
        let mut failure = None;
        if ok == 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                return Err(e.into());
            }
            // SAFETY: Caller owns the manual reset event until completion.
            let wait = unsafe { WaitForSingleObject(event, timeout) };
            if wait != WAIT_OBJECT_0 {
                if wait != WAIT_TIMEOUT {
                    failure = Some(io::Error::last_os_error())
                }
                // SAFETY: Cancel this operation only and drain even if completion won.
                if unsafe { CancelIoEx(self.file.as_raw_handle(), ov) } == 0 {
                    let err = io::Error::last_os_error();
                    if err.raw_os_error() != Some(ERROR_NOT_FOUND as i32) {
                        failure = Some(err)
                    }
                }
            }
        }
        let mut n = 0;
        // SAFETY: Stack request and all buffers are still exclusively reserved.
        let done = unsafe { (self.api.result)(self.interface, ov, &mut n, 1) };
        if let Some(e) = failure {
            return Err(e.into());
        }
        if done == 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_OPERATION_ABORTED as i32) && timeout == 2 {
                return Err(Error::Nak);
            }
            return Err(err.into());
        }
        Ok(n as usize)
    }

    fn io(&self, t: Transfer, data: &mut [u8]) -> Result<usize> {
        // SAFETY: Null security attributes and name create a private manual-reset event.
        let raw = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        // SAFETY: The valid event handle is newly owned.
        let event = unsafe { OwnedHandle::from_raw_handle(raw) };
        let mut request = OVERLAPPED {
            hEvent: event.as_raw_handle(),
            ..Default::default()
        };
        let ov = &raw mut request;
        let ep = t.endpoint();
        let ptr = super::transfer_buffer(data);
        let len = data.len() as u32;
        let h = self.interface;
        if let Transfer::Isoch(_) = t {
            let pipe = self
                .pipes()?
                .1
                .into_iter()
                .find(|p| p.id == ep && p.kind == 1 && p.bytes > 0)
                .ok_or(Error::Stall)?;
            if len == 0 || !len.is_multiple_of(pipe.bytes) {
                return Err(Error::Stall);
            }
            let count = len / pipe.bytes;
            let mut packets = vec![[0; 3]; count as usize];
            let mut reg = ptr::null_mut();
            // SAFETY: Exclusive data slice spans the entire registration and drain.
            check(unsafe { (self.api.register)(h, ep, ptr, len, &mut reg) })?;
            // SAFETY: One USBD_ISO_PACKET_DESCRIPTOR per interval, stable until finish.
            let ok = unsafe {
                if t.input() {
                    (self.api.iso_in)(reg, 0, len, 0, count, packets.as_mut_ptr(), ov)
                } else {
                    (self.api.iso_out)(reg, 0, len, 0, ov)
                }
            };
            let result = self.finish(ok, ov, raw, 1000);
            // SAFETY: No operation references the registration after finish.
            check(unsafe { (self.api.unregister)(reg) })?;
            result?;
            if !t.input() {
                return Ok(data.len());
            }
            let mut total = 0;
            for [offset, n, status] in packets {
                if status != 0
                    || offset.checked_add(n).is_none_or(|end| end > len)
                    || n > pipe.bytes
                    || offset < total
                {
                    return Err(Error::Transaction);
                }
                data.copy_within(offset as usize..(offset + n) as usize, total as usize);
                total += n;
            }
            return Ok(total as usize);
        }
        // SAFETY: Setup is an eight-byte value. Data, OVERLAPPED and event
        // stay live and untouched through the mandatory completion drain.
        let ok = unsafe {
            match t {
                Transfer::Control(s) => {
                    (self.api.control)(h, Setup(s), ptr, len, ptr::null_mut(), ov)
                }
                _ if t.input() => (self.api.read)(h, ep, ptr, len, ptr::null_mut(), ov),
                _ => (self.api.write)(h, ep, ptr, len, ptr::null_mut(), ov),
            }
        };
        let n = self.finish(ok, ov, raw, if ep != 0 && t.input() { 2 } else { 1000 })?;
        if n > data.len() {
            return Err(Error::Babble);
        }
        Ok(n)
    }
}
impl HostUsbTransport for WinUsb {
    fn speed(&self) -> Speed {
        self.speed
    }
    fn hotplug(&mut self) -> Result<()> {
        self.attached = true;
        Ok(())
    }
    fn unplug(&mut self) -> Result<()> {
        self.cancel(None)?;
        self.attached = false;
        Ok(())
    }
    fn reset(&mut self) -> Result<()> {
        self.cancel(None)?;
        for p in self.pipes()?.1 {
            // SAFETY: Pipe belongs to this live interface.
            check(unsafe { (self.api.reset)(self.interface, p.id) })?;
        }
        if self.alternate != 0 {
            self.set_alt(0)?
        }
        Ok(())
    }
    fn cancel(&mut self, ep: Option<u8>) -> Result<()> {
        if ep == Some(0) {
            return Ok(());
        }
        let pipes = self.pipes()?.1;
        if ep.is_some_and(|id| !pipes.iter().any(|p| p.id == id)) {
            return Err(Error::Stall);
        }
        for p in pipes {
            if ep.is_none_or(|id| id == p.id) {
                // SAFETY: Exclusive owner of the enumerated interface pipe.
                check(unsafe { (self.api.abort)(self.interface, p.id) })?;
            }
        }
        Ok(())
    }
    fn transfer(&mut self, t: Transfer, data: &mut [u8]) -> Result<usize> {
        if !self.attached {
            return Err(Error::Disconnected);
        }
        t.check(data.len())?;
        match t {
            Transfer::Control([0, 5, 0..=127, 0, 0, 0, 0, 0]) => Ok(0),
            Transfer::Control([0, 9, v, 0, 0, 0, 0, 0]) => {
                let mut config = [0];
                if self.io(Transfer::Control([128, 8, 0, 0, 0, 0, 1, 0]), &mut config)? != 1
                    || config[0] != v
                {
                    return Err(Error::Stall);
                }
                Ok(0)
            }
            Transfer::Control([1, 11, v, 0, i, 0, 0, 0]) if i == self.pipes()?.0 => {
                self.set_alt(v)?;
                Ok(0)
            }
            Transfer::Control([0, 5 | 9, ..] | [1, 11, ..]) => Err(Error::Stall),
            _ => self.io(t, data),
        }
    }
}
impl WinUsb {
    fn set_alt(&mut self, alt: u8) -> Result<()> {
        // SAFETY: No outstanding requests, live WinUSB interface.
        check(unsafe { (self.api.alt)(self.interface, alt) })?;
        self.alternate = alt;
        Ok(())
    }
}
impl Drop for WinUsb {
    fn drop(&mut self) {
        // SAFETY: Exactly one successful Initialize. File and DLL still live.
        if let Err(e) = check(unsafe { (self.api.free)(self.interface) }) {
            eprintln!("WinUsb_Free: {e}")
        }
    }
}
