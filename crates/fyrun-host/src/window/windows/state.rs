//! Window state, shared control flags, RAII guard and GDI presentation for the Win32 backend.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, DIB_RGB_COLORS, EndPaint, HALFTONE, HDC,
    PAINTSTRUCT, SRCCOPY, SetBrushOrgEx, SetStretchBltMode, StretchDIBits,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DestroyWindow, GWLP_USERDATA, GetClientRect, KillTimer, PostQuitMessage, SetWindowLongPtrW,
};

use super::super::cursor::{AgentCursorOverlay, AgentCursorState};
use super::super::input::AsyncInputQueue;
use super::super::overlay::{FrameDedup, draw_agent_cursor_bgra, rgba_to_bgra};
use super::super::{FrameSnapshot, HwndSlot, WindowFrameSource};
use super::REFRESH_TIMER_ID;

/// Control state shared across the window procedure, the input worker and the outer loop.
pub(super) struct WindowShared {
    pub(super) stop: Arc<AtomicBool>,
    pub(super) hwnd_slot: HwndSlot,
    pub(super) destroyed: AtomicBool,
    pub(super) quit_posted: AtomicBool,
    pub(super) loop_running: AtomicBool,
    pub(super) syncing: AtomicBool,
    pub(super) fatal_error: OnceLock<String>,
    pending_payloads: Mutex<Vec<Box<dyn Any + Send>>>,
}

impl WindowShared {
    pub(super) fn new(stop: Arc<AtomicBool>, hwnd_slot: HwndSlot) -> Self {
        Self {
            stop,
            hwnd_slot,
            destroyed: AtomicBool::new(false),
            quit_posted: AtomicBool::new(false),
            loop_running: AtomicBool::new(false),
            syncing: AtomicBool::new(false),
            fatal_error: OnceLock::new(),
            pending_payloads: Mutex::new(Vec::new()),
        }
    }

    /// Posts `WM_QUIT` at most once while the message loop is running.
    pub(super) fn request_quit(&self) {
        if self.loop_running.load(Ordering::Acquire)
            && !self.quit_posted.swap(true, Ordering::AcqRel)
        {
            // SAFETY: `PostQuitMessage` queues `WM_QUIT` for the calling window thread only.
            unsafe {
                PostQuitMessage(0);
            }
        }
    }

    /// Records the first fatal error and raises `stop` so the window loop exits.
    pub(super) fn record_fatal(&self, message: String) {
        self.fatal_error.get_or_init(|| message);
        self.stop.store(true, Ordering::Release);
    }

    /// Records a caught panic payload as the fatal error without dropping unknown payloads
    /// inside an `extern "system"` frame (their `Drop` may itself panic).
    pub(super) fn record_panic(&self, context: &str, payload: Box<dyn Any + Send>) {
        let (message, unknown) = match payload.downcast::<String>() {
            Ok(text) => (format!("{context}: {text}"), None),
            Err(payload) => match payload.downcast::<&'static str>() {
                Ok(text) => (format!("{context}: {text}"), None),
                Err(payload) => (
                    format!("{context}: non-string panic payload"),
                    Some(payload),
                ),
            },
        };
        if let Some(payload) = unknown {
            let mut pending = self
                .pending_payloads
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            pending.push(payload);
        }
        self.record_fatal(message);
    }

    /// Drops stashed non-string panic payloads on a normal Rust frame.
    ///
    /// Each payload's `Drop` runs inside `catch_unwind`; a panicking `Drop` is contained and its
    /// secondary panic payload is forgotten so it can never panic again.
    pub(super) fn dispose_panic_payloads(&self) {
        let payloads = {
            let mut pending = self
                .pending_payloads
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut *pending)
        };
        for payload in payloads {
            let result = catch_unwind(AssertUnwindSafe(move || {
                drop(payload);
            }));
            if let Err(secondary) = result {
                std::mem::forget(secondary);
            }
        }
    }
}

impl Drop for WindowShared {
    fn drop(&mut self) {
        self.dispose_panic_payloads();
    }
}

/// UI-thread-owned state; only accessed through the surrounding [`RefCell`] critical sections.
pub(super) struct WindowState {
    frame_source: Arc<dyn WindowFrameSource>,
    pub(super) agent_cursor: Arc<Mutex<AgentCursorState>>,
    pub(super) input: Arc<AsyncInputQueue>,
    on_close: Option<Box<dyn FnMut() + Send>>,
    bgra: Arc<Vec<u8>>,
    present: Option<Arc<Vec<u8>>>,
    bgra_w: u32,
    bgra_h: u32,
    dedup: FrameDedup,
    last_overlay_visible: bool,
    pub(super) buttons: u8,
    close_requested: bool,
    pub(super) pending_user_action: Option<Instant>,
}

impl WindowState {
    pub(super) fn new(
        frame_source: Arc<dyn WindowFrameSource>,
        agent_cursor: Arc<Mutex<AgentCursorState>>,
        input: Arc<AsyncInputQueue>,
        on_close: Box<dyn FnMut() + Send>,
    ) -> Self {
        Self {
            frame_source,
            agent_cursor,
            input,
            on_close: Some(on_close),
            bgra: Arc::default(),
            present: None,
            bgra_w: 0,
            bgra_h: 0,
            dedup: FrameDedup::new(),
            last_overlay_visible: false,
            buttons: 0,
            close_requested: false,
            pending_user_action: None,
        }
    }

    /// Flushes a deferred user-action timestamp with a non-blocking `try_lock`.
    pub(super) fn flush_pending_user_action(&mut self) {
        if let Some(at) = self.pending_user_action
            && let Ok(mut cursor) = self.agent_cursor.try_lock()
        {
            cursor.record_user_action_if_newer(at);
            self.pending_user_action = None;
        }
    }

    /// Records explicit user input without ever blocking on the shared cursor mutex.
    pub(super) fn notify_user_action(&mut self, now: Instant) {
        self.pending_user_action = Some(now);
        self.flush_pending_user_action();
    }

    pub(super) fn close_requested(&self) -> bool {
        self.close_requested
    }

    pub(super) fn on_close_callback(&mut self) -> Option<Box<dyn FnMut() + Send>> {
        self.close_requested = true;
        self.on_close.take()
    }

    pub(super) fn restore_on_close(&mut self, callback: Box<dyn FnMut() + Send>) {
        if self.on_close.is_none() {
            self.on_close = Some(callback);
        }
    }

    fn apply_frame(
        &mut self,
        snapshot: Option<FrameSnapshot>,
        overlay: Option<AgentCursorOverlay>,
    ) -> bool {
        let mut dirty = false;
        if let Some(frame) = snapshot
            && self
                .dedup
                .should_convert(frame.generation, frame.width, frame.height)
        {
            // Release our own clean snapshot before make_mut. Only an active
            // painter may now force copy-on-write.
            if !self.last_overlay_visible {
                self.present = None;
            }
            if rgba_to_bgra(
                &frame.rgba,
                frame.width,
                frame.height,
                Arc::make_mut(&mut self.bgra),
            ) {
                self.bgra_w = frame.width;
                self.bgra_h = frame.height;
                self.dedup
                    .mark_converted(frame.generation, frame.width, frame.height);
                dirty = true;
            }
        }
        dirty |= overlay.is_some() || self.last_overlay_visible;
        self.last_overlay_visible = overlay.is_some();
        if (dirty || self.present.is_none()) && !self.bgra.is_empty() {
            if let Some(ov) = overlay {
                let mut present = self.bgra.as_ref().clone();
                draw_agent_cursor_bgra(&mut present, self.bgra_w, self.bgra_h, ov);
                self.present = Some(Arc::new(present));
            } else {
                self.present = Some(Arc::clone(&self.bgra));
            }
        }
        dirty
    }

    /// Cheaply snapshots the current presentation buffer so painting holds no `RefCell` borrow.
    fn paint_snapshot(&self) -> Option<(Arc<Vec<u8>>, u32, u32)> {
        self.present
            .clone()
            .map(|frame| (frame, self.bgra_w, self.bgra_h))
    }
}

fn blit(hdc: HDC, hwnd: HWND, frame_buf: &[u8], width: u32, height: u32) -> bool {
    let mut rect = RECT::default();
    // SAFETY: `hwnd` is live and `rect` is valid stack storage.
    if unsafe { GetClientRect(hwnd, &mut rect) } == 0 {
        eprintln!(
            "[fyrun-host] GetClientRect: {}",
            std::io::Error::last_os_error()
        );
        return false;
    }
    let dest_w = rect.right - rect.left;
    let dest_h = rect.bottom - rect.top;
    // N4: validate dimensions fit the signed Win32 header fields before negating height.
    let Ok(src_w) = i32::try_from(width) else {
        return false;
    };
    let Ok(src_h) = i32::try_from(height) else {
        return false;
    };
    if dest_w <= 0 || dest_h <= 0 || src_w <= 0 || src_h <= 0 || frame_buf.is_empty() {
        return false;
    }

    // SAFETY: A zeroed `BITMAPINFO` is valid header/color-table storage.
    let mut bmi: BITMAPINFO = unsafe { std::mem::zeroed() };
    bmi.bmiHeader = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: src_w,
        biHeight: -src_h,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB,
        ..Default::default()
    };
    // SAFETY: `hdc` is the live paint DC, `bmi` describes the 32-bit top-down BGRA
    // `frame_buf`, and all pointers remain valid for the duration of the call.
    let lines = unsafe {
        if SetStretchBltMode(hdc, HALFTONE) == 0
            || SetBrushOrgEx(hdc, 0, 0, std::ptr::null_mut()) == 0
        {
            eprintln!(
                "[fyrun-host] GDI stretch setup: {}",
                std::io::Error::last_os_error()
            );
            return false;
        }
        StretchDIBits(
            hdc,
            0,
            0,
            dest_w,
            dest_h,
            0,
            0,
            src_w,
            src_h,
            frame_buf.as_ptr().cast(),
            &bmi,
            DIB_RGB_COLORS,
            SRCCOPY,
        )
    };
    if lines <= 0 {
        eprintln!("[fyrun-host] StretchDIBits returned {lines}");
    }
    lines > 0
}

/// Pinned per-window context: shared control state plus a `RefCell`-guarded UI state.
pub(super) struct WindowContext {
    pub(super) native: super::super::NativeWindow,
    pub(super) placement: Cell<Option<super::fullscreen::Placement>>,
    pub(super) transitioning: Cell<bool>,
    pub(super) shared: Arc<WindowShared>,
    pub(super) state: RefCell<WindowState>,
}

/// Reads the latest frame without holding any `RefCell` borrow across `latest_frame()`.
pub(super) fn sync_and_present(ctx: &WindowContext) -> bool {
    // Attempt the deferred cursor write-back on every timer tick, even when a refresh is
    // already in flight and the frame sync below is skipped.
    if let Ok(mut state) = ctx.state.try_borrow_mut() {
        state.flush_pending_user_action();
    }
    if ctx.shared.syncing.swap(true, Ordering::AcqRel) {
        // A nested refresh is already in flight; skip this tick explicitly.
        return false;
    }
    let (frame_source, agent_cursor) = {
        let Ok(state) = ctx.state.try_borrow() else {
            ctx.shared.syncing.store(false, Ordering::Release);
            return false;
        };
        (
            Arc::clone(&state.frame_source),
            Arc::clone(&state.agent_cursor),
        )
    };
    // External callback runs with no borrow held; nested messages use `try_borrow_mut`.
    let snapshot = frame_source.latest_frame();
    let overlay = {
        let pending = ctx
            .state
            .try_borrow()
            .map(|state| state.pending_user_action.is_some())
            .unwrap_or(true);
        if pending {
            None
        } else {
            agent_cursor
                .try_lock()
                .ok()
                .and_then(|cursor| cursor.visible_overlay(Instant::now()))
        }
    };
    let dirty = match ctx.state.try_borrow_mut() {
        Ok(mut state) => {
            state.apply_frame(snapshot, overlay)
                || (state.present.is_some() && !ctx.native.control.snapshot().first_frame_presented)
        }
        Err(_) => false,
    };
    ctx.shared.syncing.store(false, Ordering::Release);
    dirty
}

/// Paints a snapshot of the current presentation buffer.
///
/// The `RefCell` borrow is released before `BeginPaint`, so synchronous `WM_ERASEBKGND` and any
/// nested message (including a cross-thread `SendMessageW`) can borrow state freely. If a
/// mutable borrow is active the paint is skipped before `BeginPaint` so the update region stays
/// pending for a later `WM_PAINT`.
pub(super) fn paint_window(hwnd: HWND, ctx: &WindowContext) {
    let snapshot = match ctx.state.try_borrow() {
        Ok(state) => Some(state.paint_snapshot()),
        Err(_) => None,
    };
    let Some(snapshot) = snapshot else {
        return;
    };
    // SAFETY: A zeroed `PAINTSTRUCT` is valid out-parameter storage for `BeginPaint`.
    let mut ps: PAINTSTRUCT = unsafe { std::mem::zeroed() };
    // SAFETY: `hwnd` is live and no `RefCell` borrow is held, so `BeginPaint`'s synchronous
    // `WM_ERASEBKGND` and any nested message are safe.
    let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
    if hdc.is_null() {
        eprintln!(
            "[fyrun-host] BeginPaint: {}",
            std::io::Error::last_os_error()
        );
        return;
    }
    let painted = snapshot.and_then(|(frame, width, height)| {
        blit(hdc, hwnd, &frame, width, height).then_some((width, height))
    });
    // SAFETY: `hdc` and `ps` came from the successful `BeginPaint` call above.
    unsafe {
        EndPaint(hwnd, &ps);
    }
    if let Some((width, height)) = painted {
        ctx.native.presented(width, height);
    }
}

/// Kills the timer and destroys the HWND on every exit path of the window loop.
pub(super) struct WindowGuard {
    hwnd: HWND,
    shared: Arc<WindowShared>,
}

impl WindowGuard {
    pub(super) fn new(hwnd: HWND, shared: Arc<WindowShared>) -> Self {
        Self { hwnd, shared }
    }
}

impl Drop for WindowGuard {
    fn drop(&mut self) {
        *self
            .shared
            .hwnd_slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        if !self.shared.destroyed.load(Ordering::Acquire) {
            // SAFETY: `self.hwnd` is a live window owned by this thread; `KillTimer` is
            // idempotent and `DestroyWindow` synchronously delivers `WM_DESTROY` while the
            // pinned `WindowContext` is still alive.
            let destroyed = unsafe {
                KillTimer(self.hwnd, REFRESH_TIMER_ID);
                DestroyWindow(self.hwnd) != 0
            };
            if !destroyed && !self.shared.destroyed.load(Ordering::Acquire) {
                // SAFETY: `DestroyWindow` failed without `WM_DESTROY`, so the handle was not
                // destroyed or recycled; clear `GWLP_USERDATA` before the context is dropped.
                unsafe {
                    SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
                }
            }
        }
    }
}

#[cfg(test)]
#[test]
fn clean_frames_share_and_reuse_pixels_but_cursor_and_active_painters_are_isolated() {
    struct Empty;
    impl WindowFrameSource for Empty {
        fn latest_frame(&self) -> Option<FrameSnapshot> {
            None
        }
    }
    let mut state = WindowState::new(
        Arc::new(Empty),
        Default::default(),
        Default::default(),
        Box::new(|| {}),
    );
    let frame = |generation| {
        Some(FrameSnapshot {
            width: 2,
            height: 2,
            generation,
            rgba: Arc::new([generation as u8, 2, 3, 4].repeat(4)),
        })
    };
    assert!(state.apply_frame(frame(1), None));
    let first = state.paint_snapshot().unwrap().0;
    assert!(Arc::ptr_eq(&state.bgra, &first));
    let ptr = first.as_ptr();
    drop(first);
    assert!(state.apply_frame(frame(2), None));
    let second = state.paint_snapshot().unwrap().0;
    assert_eq!(ptr, second.as_ptr());
    assert!(Arc::ptr_eq(&state.bgra, &second));
    assert!(state.apply_frame(frame(3), None));
    assert_eq!(*second, [3, 2, 2, 255].repeat(4));
    let clean = [3, 2, 3, 255].repeat(4);
    assert_eq!(*state.bgra, clean);
    let cursor = AgentCursorOverlay {
        x: 0,
        y: 0,
        pressed: false,
        alpha: 1.0,
        ripple: None,
    };
    assert!(state.apply_frame(None, Some(cursor)));
    let painted = state.paint_snapshot().unwrap().0;
    assert!(!Arc::ptr_eq(&state.bgra, &painted));
    assert_ne!(*painted, clean);
    assert_eq!(*state.bgra, clean);
    assert!(state.apply_frame(None, None));
    assert!(Arc::ptr_eq(&state.bgra, &state.paint_snapshot().unwrap().0));
    assert_eq!(*state.bgra, clean);
}
