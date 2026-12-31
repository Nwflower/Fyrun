//! EWMH state belongs to the WM after mapping. Only publish observed state.
use super::{ClientMessage, Event, Window, Xid, errors};
use std::ffi::{c_long, c_ulong};
use std::io;
use std::ptr::null_mut;

const XA_ATOM: Xid = 4;

pub(super) struct Fullscreen {
    state: Xid,
    fullscreen: Xid,
    requested: bool,
}

impl Fullscreen {
    pub fn before_map(win: &Window, requested: bool) -> io::Result<Self> {
        let api = win.api;
        // SAFETY: The display is live and both atom names are terminated.
        let (state, fullscreen) = unsafe {
            (
                (api.atom)(win.display, c"_NET_WM_STATE".as_ptr(), 0),
                (api.atom)(win.display, c"_NET_WM_STATE_FULLSCREEN".as_ptr(), 0),
            )
        };
        if state == 0 || fullscreen == 0 {
            return Err(io::Error::other("X11 fullscreen atoms unavailable"));
        }
        if requested {
            // SAFETY: Xlib reads one native unsigned long for a format-32 Atom.
            let result = unsafe {
                (api.change_property)(
                    win.display,
                    win.window,
                    state,
                    XA_ATOM,
                    32,
                    0,
                    std::ptr::from_ref(&fullscreen).cast(),
                    1,
                )
            };
            if result == 0 || errors::failed() {
                return Err(io::Error::other("initial X11 fullscreen property failed"));
            }
        }
        Ok(Self {
            state,
            fullscreen,
            requested,
        })
    }

    pub fn request(&mut self, win: &Window, enabled: bool) -> io::Result<()> {
        if self.requested == enabled {
            return Ok(());
        }
        let mut event = Event([0; 24]);
        // SAFETY: XEvent is a 24-long union, aligned for XClientMessageEvent.
        // XSendEvent consumes it synchronously, with no retained Rust pointers.
        unsafe {
            let msg = &mut *event.0.as_mut_ptr().cast::<ClientMessage>();
            msg.common.kind = 33;
            msg.common.display = win.display;
            msg.common.window = win.window;
            msg.message_type = self.state;
            msg.format = 32;
            // REMOVE/ADD, first atom, no second atom, source = application.
            msg.data = [c_long::from(enabled), self.fullscreen as c_long, 0, 1, 0];
            let root = (win.api.root)(win.display, win.screen);
            if (win.api.send)(win.display, root, 0, (1 << 19) | (1 << 20), &mut event) == 0 {
                return Err(io::Error::other("XSendEvent fullscreen request failed"));
            }
            (win.api.flush)(win.display);
        }
        if errors::failed() {
            return Err(io::Error::other("X11 fullscreen flush failed"));
        }
        self.requested = enabled;
        Ok(())
    }

    pub fn observed(&self, win: &Window) -> io::Result<bool> {
        let (mut ty, mut format, mut count, mut remaining) = (0, 0, 0, 0);
        let mut data = null_mut();
        const LIMIT: c_long = 1024;
        // SAFETY: Local outputs are writable. Xlib widens format-32 values to
        // native longs. Only inspect the checked array before XFree.
        unsafe {
            let rc = (win.api.get_property)(
                win.display,
                win.window,
                self.state,
                0,
                LIMIT,
                0,
                XA_ATOM,
                &mut ty,
                &mut format,
                &mut count,
                &mut remaining,
                &mut data,
            );
            let result = if rc != 0 || errors::failed() || remaining != 0 {
                Err(io::Error::other("XGetWindowProperty _NET_WM_STATE failed"))
            } else if ty == 0 || count == 0 {
                Ok(false)
            } else if ty != XA_ATOM || format != 32 || data.is_null() || count > LIMIT as c_ulong {
                Err(io::Error::other("malformed _NET_WM_STATE"))
            } else {
                Ok(
                    std::slice::from_raw_parts(data.cast::<Xid>(), count as usize)
                        .contains(&self.fullscreen),
                )
            };
            if !data.is_null() {
                (win.api.free)(data.cast());
            }
            result
        }
    }
}
