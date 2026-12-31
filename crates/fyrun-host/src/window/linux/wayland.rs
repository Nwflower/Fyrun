//! Wayland core + stable xdg-shell v1. Object IDs are allocated in request order.
mod seat;
use super::wayland_wire::{Event, Request, next};
use super::{Ui, WindowOutcome, byte_len, readable};
use crate::retry::interrupted;
use seat::{Output, Scroll};
use std::collections::BTreeMap;
use std::ffi::{OsStr, c_char};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::{fs::FileExt, net::UnixStream};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const DISPLAY: u32 = 1;
const REGISTRY: u32 = 2;
const SYNC: u32 = 3;
const COMPOSITOR: u32 = 4;
const SHM: u32 = 5;
const WM: u32 = 6;
const SURFACE: u32 = 7;
const XDG: u32 = 8;
const TOP: u32 = 9;
const SEAT: u32 = 10;

pub(super) fn run(ui: &mut Ui, name: &OsStr) -> io::Result<Option<WindowOutcome>> {
    let path = PathBuf::from(name);
    let path = if path.is_absolute() {
        path
    } else if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        PathBuf::from(dir).join(path)
    } else {
        return Ok(None);
    };
    let stream = match super::socket::open(path.as_os_str().as_encoded_bytes(), false) {
        Ok(socket) => socket,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::PermissionDenied
                    | io::ErrorKind::WouldBlock
            ) =>
        {
            eprintln!("[fyrun-host] Wayland {path:?}: {e}");
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    stream.set_write_timeout(Some(Duration::from_millis(100)))?;
    let mut client = Client::new(stream);
    client.send(DISPLAY, 1, &[REGISTRY])?;
    client.send(DISPLAY, 0, &[SYNC])?;
    let start = Instant::now();
    let mut pending = Vec::new();
    let mut bytes = [0u8; 8192];
    loop {
        if ui.stopped() {
            return Ok(Some(WindowOutcome::Stopped));
        }
        if !client.configured && start.elapsed() > Duration::from_secs(3) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Wayland configure timeout",
            ));
        }
        if readable(client.stream.as_raw_fd())? {
            // We consume raw evdev events, never the keymap. Linux read(2) discards and closes
            // ancillary descriptors (including wl_keyboard.keymap) without installing them.
            let count = interrupted(|| client.stream.read(&mut bytes))?;
            if count == 0 {
                return Err(io::Error::other("Wayland EOF"));
            }
            pending.extend_from_slice(&bytes[..count]);
            let mut rest = pending.as_slice();
            while let Some(event) = next(&mut rest)? {
                if client.dispatch(ui, event)? {
                    return Ok(Some(WindowOutcome::Closed));
                }
            }
            pending.drain(..pending.len() - rest.len());
        }
        if client.ready {
            client.request_fullscreen(ui.native.requested())?;
        }
        if client.configured {
            client.paint(ui)?;
        }
    }
}

struct Client {
    stream: UnixStream,
    globals: [Option<u32>; 4],
    next_id: u32,
    seat: Option<u32>,
    seat_version: u32,
    ready: bool,
    pending_outputs: BTreeMap<u32, u32>,
    outputs: BTreeMap<u32, Output>,
    scale: u32,
    scroll: Scroll,
    pointer: Option<u32>,
    keyboard: Option<u32>,
    pending_size: Option<(u32, u32, bool)>,
    requested: bool,
    fullscreen: bool,
    configured: bool,
    pool: Option<Pool>,
    redraw: bool,
}

const GLOBALS: [(&str, u32, u32); 4] = [
    ("wl_compositor", 4, COMPOSITOR),
    ("wl_shm", 1, SHM),
    ("xdg_wm_base", 1, WM),
    ("wl_seat", 1, SEAT),
];

impl Client {
    fn new(stream: UnixStream) -> Self {
        Self {
            stream,
            globals: [None; 4],
            next_id: SEAT,
            seat: None,
            seat_version: 1,
            ready: false,
            pending_outputs: BTreeMap::new(),
            outputs: BTreeMap::new(),
            scale: 1,
            scroll: Scroll::default(),
            pointer: None,
            keyboard: None,
            pending_size: None,
            requested: false,
            fullscreen: false,
            configured: false,
            pool: None,
            redraw: true,
        }
    }

    fn send(&mut self, id: u32, op: u16, words: &[u32]) -> io::Result<()> {
        self.stream
            .write_all(&Request::new(id, op).words(words).encode()?)
    }

    fn request_fullscreen(&mut self, enabled: bool) -> io::Result<()> {
        if enabled != self.requested {
            if enabled {
                self.send(TOP, 11, &[0])?;
            } else {
                self.send(TOP, 12, &[])?;
            }
            self.requested = enabled;
        }
        Ok(())
    }

    fn setup(&mut self, title: &str, fullscreen: bool) -> io::Result<()> {
        for (slot, (interface, version, id)) in GLOBALS.into_iter().enumerate() {
            if id == SEAT {
                self.send(COMPOSITOR, 0, &[SURFACE])?;
                self.send(WM, 2, &[XDG, SURFACE])?;
                self.send(XDG, 1, &[TOP])?;
                self.stream
                    .write_all(&Request::new(TOP, 2).string(title)?.encode()?)?;
            }
            let Some(name) = self.globals[slot] else {
                if id == SEAT {
                    break;
                }
                return Err(io::Error::other(format!("missing {interface} v{version}")));
            };
            if id == SEAT {
                self.bind_seat(name)?;
            } else {
                self.bind(name, interface, version, id)?;
            }
        }
        self.ready = true;
        for (name, version) in std::mem::take(&mut self.pending_outputs) {
            self.bind_output(name, version)?;
        }
        self.request_fullscreen(fullscreen)?;
        self.send(SURFACE, 6, &[])
    }

    fn alloc(&mut self) -> io::Result<u32> {
        if self.next_id >= 0xff00_0000 {
            return Err(io::Error::other("Wayland object IDs exhausted"));
        }
        let id = self.next_id;
        self.next_id += 1;
        Ok(id)
    }

    fn dispatch(&mut self, ui: &mut Ui, event: Event<'_>) -> io::Result<bool> {
        let mut a = event.args;
        match (event.object, event.opcode) {
            (DISPLAY, 0) => {
                let (id, code, text) = (a.word()?, a.word()?, a.string()?);
                return Err(io::Error::other(format!(
                    "Wayland object {id} error {code}: {text}"
                )));
            }
            (DISPLAY, 1) => {
                a.word()?;
            } // delete_id: IDs are never recycled.
            (REGISTRY, 0) => {
                let (name, interface, version) = (a.word()?, a.string()?, a.word()?);
                if interface == "wl_output" && version >= 2 {
                    if self.ready {
                        self.bind_output(name, version)?;
                    } else {
                        self.pending_outputs.insert(name, version);
                    }
                }
                if interface == "wl_seat" && self.globals[3].is_none() && version > 0 {
                    self.seat_version = version.min(8);
                    if self.ready {
                        self.bind_seat(name)?;
                    }
                }
                for (slot, (expected, min, _)) in GLOBALS.iter().enumerate() {
                    if interface == *expected && version >= *min {
                        self.globals[slot].get_or_insert(name);
                    }
                }
            }
            (SYNC, 0) => {
                a.word()?;
                self.setup(&ui.config.title, ui.native.requested())?;
            }
            (WM, 0) => self.send(WM, 3, &[a.word()?])?,
            (TOP, 0) => {
                let (w, h) = (a.signed()?, a.signed()?);
                let (states, trailing) = a.array()?.as_chunks::<4>();
                if !trailing.is_empty() {
                    return Err(io::Error::other("invalid xdg_toplevel states"));
                }
                let fullscreen = states.contains(&2u32.to_ne_bytes());
                self.pending_size = Some((
                    if w > 0 { w as u32 } else { ui.width },
                    if h > 0 { h as u32 } else { ui.height },
                    fullscreen,
                ));
            }
            (TOP, 1) => return Ok(true),
            (XDG, 0) => {
                self.send(XDG, 4, &[a.word()?])?;
                if let Some((width, height, fullscreen)) = self.pending_size.take() {
                    (ui.width, ui.height) = (width, height);
                    self.fullscreen = fullscreen;
                }
                self.configured = true;
                self.redraw = true;
            }
            (REGISTRY, 1) => self.remove_global(ui, a.word()?)?,
            (SURFACE, op @ 0..=1) => {
                if let Some(output) = self.outputs.get_mut(&a.word()?) {
                    output.entered = op == 0;
                }
            }
            (id, 3) if self.outputs.contains_key(&id) => {
                let scale = a.signed()?;
                if scale < 1 {
                    return Err(io::Error::other("invalid Wayland output scale"));
                }
                if let Some(output) = self.outputs.get_mut(&id) {
                    output.scale = scale as u32;
                }
            }
            (id, 0) if self.seat == Some(id) => self.capabilities(ui, a.word()?)?,
            (id, op) if Some(id) == self.pointer => self.pointer_event(ui, op, a)?,
            (id, 2) if Some(id) == self.keyboard => ui.release_keys(),
            (id, 3) if Some(id) == self.keyboard => {
                a.word()?;
                a.word()?;
                let (key, pressed) = (a.word()?, a.word()? != 0);
                if let Ok(code) = u16::try_from(key) {
                    ui.key(code, pressed);
                }
            }
            (id, 0) => {
                if let Some(pool) = &mut self.pool
                    && let Some(i) = pool.buffers.iter().position(|&b| b == id)
                {
                    pool.busy[i] = false;
                }
            }
            _ => {}
        }
        Ok(false)
    }

    fn paint(&mut self, ui: &mut Ui) -> io::Result<()> {
        let scale = self
            .outputs
            .values()
            .filter(|o| o.entered)
            .map(|o| o.scale)
            .max()
            .unwrap_or(1);
        let size = (ui
            .width
            .checked_mul(scale)
            .zip(ui.height.checked_mul(scale)))
        .ok_or_else(|| io::Error::other("Wayland scaled size overflow"))?;
        if scale != self.scale {
            self.send(SURFACE, 8, &[scale])?;
            self.scale = scale;
            self.redraw = true;
        }
        if self.pool.as_ref().is_none_or(|p| p.size != size) {
            if let Some(old) = self.pool.take() {
                // Destroying a busy wl_buffer is legal; its backing is never reused.
                for id in old.buffers {
                    self.send(id, 0, &[])?;
                }
            }
            self.pool = Some(self.create_pool(size)?);
        }
        let pool = self
            .pool
            .as_mut()
            .ok_or_else(|| io::Error::other("missing shm pool"))?;
        let Some(index) = pool.free_slot() else {
            return Ok(());
        };
        if !ui.render(self.redraw, size)? {
            return Ok(());
        }
        let pixels = &ui.frame.output;
        pool.file
            .write_all_at(pixels, (index * pixels.len()) as u64)?;
        pool.busy[index] = true;
        pool.preferred = 1 - index;
        let buffer = pool.buffers[index];
        self.send(SURFACE, 1, &[buffer, 0, 0])?;
        self.send(SURFACE, 9, &[0, 0, size.0, size.1])?;
        self.send(SURFACE, 6, &[])?;
        self.redraw = false;
        if !ui.presented {
            ui.native.created(None, self.fullscreen)?;
        } else {
            ui.native.fullscreen(self.fullscreen);
        }
        ui.submitted();
        Ok(())
    }

    fn create_pool(&mut self, size: (u32, u32)) -> io::Result<Pool> {
        let len = byte_len(size)? as u32;
        // SAFETY: Static terminated name and Linux MFD_CLOEXEC.
        let raw = unsafe { memfd_create(c"reims-window".as_ptr(), 1) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: The newly returned descriptor has one owner.
        let file = unsafe { File::from_raw_fd(raw) };
        file.set_len(u64::from(len) * 2)?;
        let id = self.alloc()?;
        let request = Request::new(SHM, 0).words(&[id, len * 2]).encode()?;
        send_fd(&mut self.stream, &request, &file)?;
        let buffers = [self.alloc()?, self.alloc()?];
        for (i, buffer) in buffers.iter().enumerate() {
            self.send(
                id,
                0,
                &[*buffer, i as u32 * len, size.0, size.1, size.0 * 4, 0],
            )?;
        }
        self.send(id, 1, &[])?;
        Ok(Pool {
            size,
            file,
            buffers,
            busy: [false; 2],
            preferred: 0,
        })
    }
}

struct Pool {
    size: (u32, u32),
    file: File,
    buffers: [u32; 2],
    busy: [bool; 2],
    preferred: usize,
}
impl Pool {
    fn free_slot(&self) -> Option<usize> {
        [self.preferred, 1 - self.preferred]
            .into_iter()
            .find(|&i| !self.busy[i])
    }
}

#[repr(C)]
struct Iovec {
    base: *mut u8,
    len: usize,
}
#[repr(C)]
struct Message {
    name: *mut u8,
    namelen: u32,
    vec: *mut Iovec,
    count: usize,
    control: *mut u8,
    control_len: usize,
    flags: i32,
}
#[repr(C)]
struct Rights {
    len: usize,
    level: i32,
    kind: i32,
    fd: i32,
    padding: i32,
}
// SAFETY: Linux glibc ABI; SCM_RIGHTS cmsg_len=20, CMSG_SPACE=24 on x86-64.
unsafe extern "C" {
    fn memfd_create(name: *const c_char, flags: u32) -> i32;
    fn sendmsg(fd: i32, message: *const Message, flags: i32) -> isize;
}
fn send_fd(stream: &mut UnixStream, bytes: &[u8], file: &File) -> io::Result<()> {
    let mut vec = Iovec {
        base: bytes.as_ptr().cast_mut(),
        len: bytes.len(),
    };
    let mut control = Rights {
        len: 20,
        level: 1,
        kind: 1,
        fd: file.as_raw_fd(),
        padding: 0,
    };
    let message = Message {
        name: std::ptr::null_mut(),
        namelen: 0,
        vec: &mut vec,
        count: 1,
        control: std::ptr::from_mut(&mut control).cast(),
        control_len: size_of::<Rights>(),
        flags: 0,
    };
    let n = interrupted(|| {
        // SAFETY: Slices, control storage and descriptors remain live through sendmsg(MSG_NOSIGNAL).
        let n = unsafe { sendmsg(stream.as_raw_fd(), &message, 0x4000) };
        if n < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(n)
        }
    })?;
    if n == 0 {
        return Err(io::ErrorKind::WriteZero.into());
    }
    stream.write_all(&bytes[n as usize..])
}

#[cfg(test)]
mod tests;
