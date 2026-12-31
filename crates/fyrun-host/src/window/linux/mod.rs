//! Shared presentation and input worker for the two native Linux transports.
mod selection;
mod socket;
mod wayland;
mod wayland_wire;
mod x11;

use super::{
    AgentCursorOverlay, AsyncInputQueue, FrameDedup, NativeWindow, UiInputEvent, WindowConfig,
    WindowOutcome, draw_agent_cursor_bgra, rgba_to_bgra, scale_client_to_tablet,
};
use fyrun_types::VmmError;
use selection::Backend;
use std::io;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

pub(crate) fn run_window(
    config: WindowConfig,
    native: NativeWindow,
) -> Result<WindowOutcome, VmmError> {
    config.validate()?;
    let wayland = std::env::var_os("WAYLAND_DISPLAY").filter(|v| !v.is_empty());
    let x11 = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
    let queue = Arc::clone(&native.input);
    let sink = config.input_sink.clone();
    let input = queue.clone();
    let worker = std::thread::Builder::new()
        .name("reims-linux-input".into())
        .spawn(move || {
            let mut reported = 0;
            while let Some(event) = input.pop_blocking() {
                match event {
                    UiInputEvent::Pointer { x, y, buttons }
                    | UiInputEvent::Button { x, y, buttons } => sink.pointer(x, y, buttons),
                    UiInputEvent::Scroll(delta) => sink.scroll(delta),
                    UiInputEvent::Key { code, pressed } => sink.key(code, pressed),
                }
                let dropped = input.dropped_events();
                if dropped != reported {
                    sink.on_input_dropped(dropped);
                    reported = dropped;
                }
            }
        })
        .map_err(|e| VmmError::Device(format!("window input worker: {e}")))?;
    let mut ui = Ui::new(config, queue, native);
    // Ensure a panicking UI callback cannot leave the input worker blocked.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ui.run(wayland, x11)));
    // A compositor can disappear without delivering leave or FocusOut.
    ui.release_keys();
    ui.release_buttons();
    ui.queue.close();
    worker
        .join()
        .map_err(|_| VmmError::Device("input worker panicked".into()))?;
    let result = result.unwrap_or_else(|payload| {
        // Keep teardown callbacks out of Drop during panic unwinding.
        ui.native.destroyed();
        std::panic::resume_unwind(payload)
    });
    if matches!(result, Ok(WindowOutcome::Closed)) {
        (ui.config.on_close)();
    }
    result.map_err(|e| VmmError::Device(format!("Linux display: {e}")))
}

struct Ui {
    native: NativeWindow,
    config: WindowConfig,
    queue: Arc<AsyncInputQueue>,
    width: u32,
    height: u32,
    // Logical coordinates in 24.8 fixed point, including fractional HiDPI motion.
    point: (i32, i32),
    buttons: u8,
    frame: Frame,
    presented: bool,
}

impl Ui {
    fn new(config: WindowConfig, queue: Arc<AsyncInputQueue>, native: NativeWindow) -> Self {
        Self {
            native,
            width: config.initial_width,
            height: config.initial_height,
            config,
            queue,
            point: (0, 0),
            buttons: 0,
            frame: Frame::default(),
            presented: false,
        }
    }

    fn run(&mut self, wayland: Option<std::ffi::OsString>, x11: bool) -> io::Result<WindowOutcome> {
        let mut failure = None;
        for backend in selection::order(wayland.is_some(), x11) {
            if self.stopped() {
                return Ok(WindowOutcome::Stopped);
            }
            let result = match backend {
                Backend::Wayland => wayland::run(
                    self,
                    wayland
                        .as_deref()
                        .ok_or_else(|| io::Error::other("missing Wayland name"))?,
                ),
                Backend::X11 => x11::run(self),
            };
            self.native.destroyed();
            match result {
                Ok(Some(outcome)) => return Ok(outcome),
                Ok(None) => continue,
                Err(e) if self.presented => return Err(e),
                Err(e) => {
                    eprintln!("[fyrun-host] {backend:?} setup: {e}");
                    self.release_keys();
                    self.release_buttons();
                    failure = Some(e);
                }
            }
        }
        match failure {
            Some(e) => Err(e),
            None => Ok(WindowOutcome::HeadlessUnavailable {
                reason: "linux native window backend unavailable",
            }),
        }
    }

    fn stopped(&self) -> bool {
        self.config.stop.load(Ordering::Acquire)
    }

    fn key(&mut self, code: u16, pressed: bool) {
        if self.native.intercept(code, pressed) {
            return;
        }
        self.emit(UiInputEvent::Key { code, pressed });
    }

    fn release_keys(&mut self) {
        self.native.reset_hotkey();
        self.queue.reset_keys();
    }

    fn release_buttons(&mut self) {
        if self.buttons != 0 {
            self.pointer(Some((self.buttons, false)));
        }
    }

    fn pointer(&mut self, button: Option<(u8, bool)>) {
        let (x, y) = scale_client_to_tablet(
            self.point.0,
            self.point.1,
            (self.width as i32).saturating_mul(256),
            (self.height as i32).saturating_mul(256),
        );
        if let Some((bit, down)) = button {
            if down {
                self.buttons |= bit;
            } else {
                self.buttons &= !bit;
            }
            self.emit(UiInputEvent::Button {
                x,
                y,
                buttons: self.buttons,
            });
        } else {
            self.emit(UiInputEvent::Pointer {
                x,
                y,
                buttons: self.buttons,
            });
        }
    }

    fn emit(&self, event: UiInputEvent) {
        if let Ok(mut cursor) = self.config.agent_cursor.try_lock() {
            let now = Instant::now();
            if matches!(event, UiInputEvent::Pointer { .. }) {
                if cursor.should_suppress_window_hover(true, self.buttons, now) {
                    return;
                }
            } else {
                cursor.record_user_action(now);
            }
        }
        self.queue.push(event);
    }

    fn submitted(&mut self) {
        self.presented = true;
        let (width, height) = self.frame.source_size;
        self.native.presented(width, height);
    }

    fn render(&mut self, force: bool, target: (u32, u32)) -> io::Result<bool> {
        let mut dirty = force || self.frame.size != target;
        let frame = &mut self.frame;
        if let Some(src) = self.config.frame_source.latest_frame()
            && frame
                .dedup
                .should_convert(src.generation, src.width, src.height)
        {
            if !rgba_to_bgra(&src.rgba, src.width, src.height, &mut frame.source) {
                return Err(io::Error::other("invalid RGBA snapshot"));
            }
            frame
                .dedup
                .mark_converted(src.generation, src.width, src.height);
            frame.source_size = (src.width, src.height);
            dirty = true;
        }
        let overlay = match self.config.agent_cursor.try_lock() {
            Ok(cursor) => cursor.visible_overlay(Instant::now()),
            Err(std::sync::TryLockError::WouldBlock) => frame.overlay,
            Err(_) => return Err(io::Error::other("agent cursor mutex poisoned")),
        };
        if !dirty && frame.overlay == overlay {
            return Ok(false);
        }
        let len = byte_len(target)?;
        frame.output.resize(len, 0);
        let (sw, sh) = frame.source_size;
        if frame.source_size == target {
            frame.output.copy_from_slice(&frame.source);
        } else if sw == 0 {
            for pixel in frame.output.as_chunks_mut::<4>().0 {
                pixel.copy_from_slice(&[0, 0, 0, 255]);
            }
        } else {
            let w = target.0 as usize;
            let h = target.1 as usize;
            for (y, row) in frame.output.chunks_exact_mut(w * 4).enumerate() {
                let base = y * sh as usize / h * sw as usize;
                for (x, pixel) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let start = (base + x * sw as usize / w) * 4;
                    pixel.copy_from_slice(&frame.source[start..start + 4]);
                }
            }
        }
        if let Some(cursor) = overlay {
            draw_agent_cursor_bgra(&mut frame.output, target.0, target.1, cursor);
        }
        frame.overlay = overlay;
        frame.size = target;
        Ok(true)
    }
}

fn byte_len((w, h): (u32, u32)) -> io::Result<usize> {
    // Bound allocations driven by untrusted configure events, including both shm slots.
    (w as usize)
        .checked_mul(h as usize)
        .and_then(|n| n.checked_mul(4))
        .filter(|&n| n > 0 && n <= 256 * 1024 * 1024)
        .ok_or_else(|| io::Error::other(format!("invalid window size {w}x{h}")))
}

#[derive(Default)]
struct Frame {
    dedup: FrameDedup,
    source: Vec<u8>,
    source_size: (u32, u32),
    output: Vec<u8>,
    size: (u32, u32),
    overlay: Option<AgentCursorOverlay>,
}

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}
// SAFETY: Linux x86-64 pollfd and nfds_t.
unsafe extern "C" {
    fn poll(fds: *mut PollFd, n: usize, timeout: i32) -> i32;
}

fn readable(fd: i32) -> io::Result<bool> {
    let mut p = PollFd {
        fd,
        events: 1,
        revents: 0,
    };
    // SAFETY: One initialized, writable pollfd, borrowed for the duration of poll.
    if unsafe { poll(&mut p, 1, 16) } < 0 {
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
    if p.revents & 1 != 0 {
        return Ok(true);
    }
    if p.revents & (8 | 16 | 32) != 0 {
        return Err(io::Error::other("display socket disconnected"));
    }
    Ok(false)
}
