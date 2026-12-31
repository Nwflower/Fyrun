//! Xlib LP64 ABI. XImage borrows the converted pixels only through XPutImage.
use super::{Ui, UiInputEvent, WindowOutcome, readable, selection::evdev};
use crate::HostLibrary;
use fyrun_types::VmmError;
use std::ffi::{CString, c_char, c_long, c_ulong, c_void};
use std::io;
use std::ptr::{null, null_mut};

mod errors;
mod fullscreen;
use errors::{ErrorHandler, ExitHandler, IoHandler};

type Handle = *mut c_void;
type Xid = c_ulong;

macro_rules! xlib {
    ($($field:ident : $symbol:ident ($($arg:ty),*) -> $ret:ty),+ $(,)?)=>{
        struct Api {
            $($field:unsafe extern "C" fn($($arg),*)->$ret,)+
            _library:HostLibrary,
        }
        impl Api{
            fn load()->Result<Self,VmmError>{
                let lib=HostLibrary::open("libX11.so.6")?;
                // SAFETY: Each signature matches Xlib.h; Api retains the module through XCloseDisplay.
                unsafe {Ok(Self{$($field:lib.symbol(stringify!($symbol))?,)+_library:lib})}
            }
        }
    }
}

xlib! {
    set_error:XSetErrorHandler(Option<ErrorHandler>)->Option<ErrorHandler>,
    set_io:XSetIOErrorHandler(Option<IoHandler>)->Option<IoHandler>,
    set_exit:XSetIOErrorExitHandler(Handle,ExitHandler,Handle)->(),
    init:XInitThreads()->i32,
    open:XOpenDisplay(*const c_char)->Handle,
    screen:XDefaultScreen(Handle)->i32,
    root:XRootWindow(Handle,i32)->Xid,
    visual:XDefaultVisual(Handle,i32)->Handle,
    depth:XDefaultDepth(Handle,i32)->i32,
    create:XCreateSimpleWindow(Handle,Xid,i32,i32,u32,u32,u32,c_ulong,c_ulong)->Xid,
    title:XStoreName(Handle,Xid,*const c_char)->i32,
    atom:XInternAtom(Handle,*const c_char,i32)->Xid,
    protocols:XSetWMProtocols(Handle,Xid,*mut Xid,i32)->i32,
    select:XSelectInput(Handle,Xid,c_long)->i32,
    change_property:XChangeProperty(Handle,Xid,Xid,Xid,i32,i32,*const u8,i32)->i32,
    get_property:XGetWindowProperty(Handle,Xid,Xid,c_long,c_long,i32,Xid,*mut Xid,*mut i32,*mut c_ulong,*mut c_ulong,*mut *mut u8)->i32,
    free:XFree(Handle)->i32,
    send:XSendEvent(Handle,Xid,i32,c_long,*mut Event)->i32,
    detectable_repeat:XkbSetDetectableAutoRepeat(Handle,i32,*mut i32)->i32,
    map:XMapWindow(Handle,Xid)->i32,
    gc:XCreateGC(Handle,Xid,c_ulong,Handle)->Handle,
    image:XCreateImage(Handle,Handle,u32,i32,i32,*mut u8,u32,u32,i32,i32)->*mut Image,
    put:XPutImage(Handle,Xid,Handle,*mut Image,i32,i32,i32,i32,u32,u32)->i32,
    free_image:XDestroyImage(*mut Image)->i32,
    flush:XFlush(Handle)->i32,
    pending:XPending(Handle)->i32,
    next:XNextEvent(Handle,*mut Event)->i32,
    fd:XConnectionNumber(Handle)->i32,
    free_gc:XFreeGC(Handle,Handle)->i32,
    destroy:XDestroyWindow(Handle,Xid)->i32,
    close:XCloseDisplay(Handle)->i32,
}

#[repr(C)]
struct Image {
    width: i32,
    height: i32,
    xoffset: i32,
    format: i32,
    data: *mut u8,
    order: i32,
    bitmap_unit: i32,
    bitmap_order: i32,
    bitmap_pad: i32,
    depth: i32,
    stride: i32,
    bpp: i32,
    red: c_ulong,
    green: c_ulong,
    blue: c_ulong,
}

#[repr(C)]
struct Common {
    kind: i32,
    serial: c_ulong,
    sent: i32,
    display: Handle,
    window: Xid,
}
#[repr(C)]
struct Input {
    common: Common,
    root: Xid,
    child: Xid,
    time: c_ulong,
    x: i32,
    y: i32,
    root_x: i32,
    root_y: i32,
    state: u32,
    detail: u32,
}
#[repr(C)]
struct Configure {
    common: Common,
    window: Xid,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}
#[repr(C)]
struct ClientMessage {
    common: Common,
    message_type: Xid,
    format: i32,
    data: [c_long; 5],
}
#[repr(C)]
struct Event([c_long; 24]);

struct Window {
    api: &'static Api,
    display: Handle,
    screen: i32,
    window: Xid,
    gc: Handle,
    protocols: Xid,
    delete: Xid,
}

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: Owned XIDs belong to this open display. Close it last, including setup failures.
        unsafe {
            if !self.gc.is_null() {
                (self.api.free_gc)(self.display, self.gc);
            }
            if self.window != 0 {
                (self.api.destroy)(self.display, self.window);
            }
            (self.api.close)(self.display);
        }
    }
}

pub(super) fn run(ui: &mut Ui) -> io::Result<Option<WindowOutcome>> {
    if super::socket::local_x11_busy()? {
        eprintln!("[fyrun-host] X11 local listen queue is full");
        return Ok(None);
    }
    let api = errors::install()?;
    let result = run_display(ui, api.0);
    if errors::failed() {
        return Ok(Some(WindowOutcome::Closed));
    }
    result
}

fn run_display(ui: &mut Ui, api: &'static Api) -> io::Result<Option<WindowOutcome>> {
    let title = CString::new(ui.config.title.as_str()).map_err(io::Error::other)?;
    if ui.width > 65535 || ui.height > 65535 {
        return Err(io::Error::other("X11 dimensions exceed CARD16"));
    }
    // SAFETY: Xlib threading and global handlers are initialized. Null selects DISPLAY.
    let display = unsafe { (api.open)(null()) };
    if display.is_null() {
        eprintln!("[fyrun-host] XOpenDisplay could not connect");
        return Ok(None);
    }
    // SAFETY: The display, default screen and root remain valid until Window::drop.
    let mut win = unsafe {
        // Xlib otherwise calls exit after the global I/O handler returns.
        (api.set_exit)(display, errors::io_exit, null_mut());
        let screen = (api.screen)(display);
        let root = (api.root)(display, screen);
        let window = (api.create)(display, root, 0, 0, ui.width, ui.height, 0, 0, 0);
        Window {
            api,
            display,
            screen,
            window,
            gc: null_mut(),
            protocols: 0,
            delete: 0,
        }
    };
    let api = win.api;
    let id = win.window;
    if id == 0 {
        return Err(io::Error::other("XCreateSimpleWindow failed"));
    }
    let mut fullscreen = fullscreen::Fullscreen::before_map(&win, ui.native.requested())?;
    // SAFETY: Strings are terminated. Protocol atom storage is writable for one entry.
    let fd = unsafe {
        win.protocols = (api.atom)(display, c"WM_PROTOCOLS".as_ptr(), 0);
        win.delete = (api.atom)(display, c"WM_DELETE_WINDOW".as_ptr(), 0);
        if win.protocols == 0
            || win.delete == 0
            || (api.protocols)(display, id, &mut win.delete, 1) == 0
            || (api.title)(display, id, title.as_ptr()) == 0
        {
            return Err(io::Error::other("X11 WM setup failed"));
        }
        // Avoid X11 synthesizing release/press pairs while a chord is held.
        if ui.native.has_hotkey() {
            let mut supported = 0;
            if (api.detectable_repeat)(display, 1, &mut supported) == 0 || supported == 0 {
                return Err(io::Error::other(
                    "XKB detectable auto-repeat unavailable for exit hotkey",
                ));
            }
        }
        // Key, button, pointer motion, exposure, structure, focus and property notifications.
        (api.select)(
            display,
            id,
            15 | (1 << 6) | (1 << 15) | (1 << 17) | (1 << 21) | (1 << 22),
        );
        win.gc = (api.gc)(display, id, 0, null_mut());
        if win.gc.is_null() {
            return Err(io::Error::other("XCreateGC failed"));
        }
        (api.map)(display, id);
        (api.fd)(display)
    };
    let mut dirty = true;
    let mut mapped = false;
    let mut first_map = true;
    loop {
        if ui.stopped() {
            return Ok(Some(WindowOutcome::Stopped));
        }
        let mut pending = false;
        for _ in 0..128 {
            let mut event = Event([0; 24]);
            // SAFETY: XEvent is 24 aligned longs. Only read the variant selected by its tag.
            unsafe {
                let count = (api.pending)(display);
                if errors::failed() {
                    return Ok(Some(WindowOutcome::Closed));
                }
                if count == 0 {
                    pending = false;
                    break;
                }
                pending = true;
                (api.next)(display, &mut event);
                let data = event.0.as_ptr();
                match event.0[0] as i32 {
                    kind @ 2..=6 => input(ui, kind, &*data.cast::<Input>()),
                    10 => {
                        ui.release_keys();
                        ui.release_buttons();
                    }
                    12 => dirty = true,
                    17 => {
                        win.window = 0;
                        return Ok(Some(WindowOutcome::Closed));
                    }
                    18 => {
                        mapped = false;
                        ui.native.destroyed();
                    }
                    19 => {
                        mapped = true;
                        dirty = true;
                        let observed = fullscreen.observed(&win)?;
                        if first_map {
                            ui.native.created(Some(id), observed)?;
                            first_map = false;
                        } else {
                            ui.native.remapped(id, observed);
                        }
                    }
                    28 if mapped => ui.native.fullscreen(fullscreen.observed(&win)?),
                    22 => {
                        let cfg = &*data.cast::<Configure>();
                        if cfg.width > 0 && cfg.height > 0 {
                            ui.width = cfg.width as u32;
                            ui.height = cfg.height as u32;
                        }
                    }
                    33 => {
                        let msg = &*data.cast::<ClientMessage>();
                        if msg.common.window == id
                            && msg.message_type == win.protocols
                            && msg.format == 32
                            && msg.data[0] as Xid == win.delete
                        {
                            return Ok(Some(WindowOutcome::Closed));
                        }
                    }
                    _ => {}
                }
            }
        }
        if mapped {
            fullscreen.request(&win, ui.native.requested())?;
            if ui.render(dirty, (ui.width, ui.height))? {
                win.draw(ui)?;
                if errors::failed() {
                    return Ok(Some(WindowOutcome::Closed));
                }
                ui.submitted();
                dirty = false;
            }
        }
        if errors::failed() || (!pending && readable(fd).is_err()) {
            return Ok(Some(WindowOutcome::Closed));
        }
    }
}

fn input(ui: &mut Ui, kind: i32, event: &Input) {
    let pressed = kind == 2 || kind == 4;
    if kind <= 3 {
        if let Some(code) = evdev(event.detail) {
            ui.key(code, pressed);
        }
        return;
    }
    ui.point = (event.x.saturating_mul(256), event.y.saturating_mul(256));
    if kind == 6 {
        ui.pointer(None);
        return;
    }
    match event.detail {
        1 => ui.pointer(Some((1, pressed))),
        2 => ui.pointer(Some((4, pressed))),
        3 => ui.pointer(Some((2, pressed))),
        4 | 5 if pressed => ui.emit(UiInputEvent::Scroll(if event.detail == 4 { 1 } else { -1 })),
        _ => {}
    }
}

impl Window {
    fn draw(&self, ui: &mut Ui) -> io::Result<()> {
        let api = &self.api;
        // SAFETY: The server's default visual is borrowed from our display. XCreateImage
        // only wraps the Vec; clear data before XDestroyImage so Xlib never frees Rust storage.
        unsafe {
            let depth = (api.depth)(self.display, self.screen);
            let visual = (api.visual)(self.display, self.screen);
            let image = (api.image)(
                self.display,
                visual,
                depth as u32,
                2,
                0,
                ui.frame.output.as_mut_ptr(),
                ui.width,
                ui.height,
                32,
                0,
            );
            let Some(header) = image.as_ref() else {
                return Err(io::Error::other("XCreateImage failed"));
            };
            let compatible = header.order == 0
                && header.bpp == 32
                && header.stride == ui.width as i32 * 4
                && (header.red, header.green, header.blue) == (0xff0000, 0xff00, 0xff);
            if compatible {
                (api.put)(
                    self.display,
                    self.window,
                    self.gc,
                    image,
                    0,
                    0,
                    0,
                    0,
                    ui.width,
                    ui.height,
                );
                (api.flush)(self.display);
            }
            (*image).data = null_mut();
            (api.free_image)(image);
            if !compatible {
                return Err(io::Error::other("X11 visual is not 32-bit BGRA"));
            }
        }
        Ok(())
    }
}
