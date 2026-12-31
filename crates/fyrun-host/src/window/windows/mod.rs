//! Native Win32 GDI display window backend.
//!
//! The loop uses blocking `GetMessageW` plus a 16 ms `WM_TIMER` refresh so titlebar drags,
//! resizes, clicks and key events have zero artificial sleep latency. Input is dispatched on a
//! dedicated worker thread through [`super::AsyncInputQueue`] so `wnd_proc` never blocks on the guest
//! input sink. Teardown is RAII-guarded and `stop()` wakes the loop immediately with
//! `WM_APP + 1`.

mod class;
mod fullscreen;
mod proc;
mod state;
mod worker;

use std::cell::{Cell, RefCell};
use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use fyrun_types::VmmError;
use windows_sys::Win32::Foundation::{GetLastError, HWND, SetLastError};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GWLP_USERDATA, GetMessageW, GetSystemMetrics, MSG, PostMessageW, SM_CXSCREEN,
    SM_CYSCREEN, SW_SHOW, SetTimer, SetWindowLongPtrW, ShowWindow, TranslateMessage, WM_APP,
};

use super::{HwndSlot, NativeWindow, WindowConfig, WindowOutcome};
use class::{WINDOW_CLASS_NAME, create_window, ensure_window_class};
use state::{WindowContext, WindowGuard, WindowShared, WindowState};
use worker::InputWorkerGuard;

pub(super) const REFRESH_TIMER_ID: usize = 1;
pub(super) const REFRESH_INTERVAL_MS: u32 = 16;
pub(super) const WM_APP_FULLSCREEN: u32 = WM_APP + 2;
pub(super) const WM_APP_STOP: u32 = WM_APP + 1;

thread_local! {
    static ACTIVE_WINDOW_LOOP: Cell<bool> = const { Cell::new(false) };
}

struct ActiveWindowLoopGuard;

impl ActiveWindowLoopGuard {
    fn enter() -> Result<Self, VmmError> {
        ACTIVE_WINDOW_LOOP.with(|active| {
            if active.get() {
                return Err(VmmError::InvalidConfig(
                    "nested run_display_window on the same thread is not supported".into(),
                ));
            }
            active.set(true);
            Ok(Self)
        })
    }
}

impl Drop for ActiveWindowLoopGuard {
    fn drop(&mut self) {
        ACTIVE_WINDOW_LOOP.with(|active| active.set(false));
    }
}

fn to_wide(value: &str) -> Vec<u16> {
    OsStr::new(value)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn enable_per_monitor_dpi_awareness() {
    type SetDpiCtxFn = unsafe extern "system" fn(isize) -> i32;
    const DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2: isize = -4;
    let user32 = to_wide("user32.dll");
    // SAFETY: `user32` is a NUL-terminated UTF-16 string naming a loaded system DLL.
    let hmod = unsafe { GetModuleHandleW(user32.as_ptr()) };
    if hmod.is_null() {
        return;
    }
    // SAFETY: `hmod` is the user32 module handle and the name is a valid NUL-terminated ASCII string.
    let entry = unsafe { GetProcAddress(hmod, c"SetProcessDpiAwarenessContext".as_ptr().cast()) };
    if let Some(entry) = entry {
        // SAFETY: `GetProcAddress` resolved `SetProcessDpiAwarenessContext`, whose documented
        // ABI is `BOOL WINAPI SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT)`.
        let set_dpi: SetDpiCtxFn = unsafe { std::mem::transmute(entry) };
        // SAFETY: `set_dpi` is the resolved entry point and `-4` is the documented
        // DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2 value. Failure only means the process
        // already has an awareness context.
        unsafe {
            set_dpi(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
    }
}

/// Best-effort wakeup. The refresh timer also checks both requests.
///
/// The HWND slot lock is held across `PostMessageW` while the window thread holds the same lock
/// when unpublishing before `DestroyWindow`, so the post can never target a freed handle.
pub(super) fn post_wakeup(slot: &HwndSlot, message: u32) {
    let slot = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(raw) = *slot {
        // SAFETY: `raw` is published by the live window thread and cleared under this same lock
        // before destruction, so the window outlives this post.
        if unsafe { PostMessageW(raw as HWND, message, 0, 0) } == 0 {
            eprintln!(
                "[fyrun-host] window wakeup failed: {}",
                io::Error::last_os_error()
            );
        }
    }
}

pub(crate) fn run_window(
    config: WindowConfig,
    hwnd_slot: HwndSlot,
    native: NativeWindow,
) -> Result<WindowOutcome, VmmError> {
    let _active_loop = ActiveWindowLoopGuard::enter()?;
    if config.stop.load(Ordering::Acquire) {
        return Ok(WindowOutcome::Stopped);
    }
    let shared = Arc::new(WindowShared::new(
        Arc::clone(&config.stop),
        Arc::clone(&hwnd_slot),
    ));
    let input_queue = Arc::clone(&native.input);
    let input_guard = InputWorkerGuard::spawn(
        Arc::clone(&input_queue),
        Arc::clone(&config.input_sink),
        Arc::clone(&shared),
    )
    .map_err(|err| VmmError::Device(format!("failed to spawn window input worker: {err}")))?;

    // Opt into Per-Monitor V2 DPI awareness so Windows DWM does not bitmap-upscale the window.
    enable_per_monitor_dpi_awareness();

    let class_name = to_wide(WINDOW_CLASS_NAME);
    let win_title = to_wide(&config.title);
    // SAFETY: A null module name requests the handle of the current executable image.
    let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
    if hinstance.is_null() {
        return Err(VmmError::Device(format!(
            "GetModuleHandleW failed: {}",
            io::Error::last_os_error()
        )));
    }
    ensure_window_class(hinstance, &class_name)?;

    // Prefer native 1:1 physical pixel size; only downscale if the framebuffer exceeds 85% of
    // the primary monitor's physical resolution.
    // SAFETY: `GetSystemMetrics` is a stateless query for a constant metric index.
    let screen_w = unsafe { GetSystemMetrics(SM_CXSCREEN) }.max(800);
    // SAFETY: `GetSystemMetrics` is a stateless query for a constant metric index.
    let screen_h = unsafe { GetSystemMetrics(SM_CYSCREEN) }.max(600);
    let max_w = (screen_w * 85) / 100;
    let max_h = (screen_h * 85) / 100;
    let mut client_w = config.initial_width as i32;
    let mut client_h = config.initial_height as i32;
    if client_w > max_w || client_h > max_h {
        let sx = f64::from(max_w) / f64::from(client_w.max(1));
        let sy = f64::from(max_h) / f64::from(client_h.max(1));
        let scale = sx.min(sy).min(1.0);
        client_w = ((f64::from(client_w) * scale).round() as i32).max(480);
        client_h = ((f64::from(client_h) * scale).round() as i32).max(320);
    }
    let hwnd = create_window(&class_name, &win_title, hinstance, client_w, client_h);
    if hwnd.is_null() {
        eprintln!(
            "[fyrun-host] warning: CreateWindowExW failed ({}); running headless",
            io::Error::last_os_error()
        );
        return Ok(WindowOutcome::HeadlessUnavailable {
            reason: "CreateWindowExW failed",
        });
    }

    let context = Box::pin(WindowContext {
        native,
        placement: Cell::new(None),
        transitioning: Cell::new(false),
        shared: Arc::clone(&shared),
        state: RefCell::new(WindowState::new(
            config.frame_source,
            config.agent_cursor,
            input_queue,
            config.on_close,
        )),
    });
    let guard = WindowGuard::new(hwnd, Arc::clone(&shared));
    let context_ptr: *const WindowContext = &*context;
    // SAFETY: `SetLastError(0)` clears stale error state before probing `SetWindowLongPtrW`.
    unsafe {
        SetLastError(0);
    }
    // SAFETY: `hwnd` is live and `context_ptr` points to the pinned `WindowContext` that lives
    // until after `WindowGuard` destroys the window and `GWLP_USERDATA` is cleared in WM_DESTROY.
    let previous = unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, context_ptr as isize) };
    if previous == 0 {
        // SAFETY: `GetLastError` reads the calling thread's last error from SetWindowLongPtrW.
        let err = unsafe { GetLastError() };
        if err != 0 {
            return Err(VmmError::Device(format!(
                "SetWindowLongPtrW(GWLP_USERDATA) failed: error {err}"
            )));
        }
    }
    // Publish the HWND only after `GWLP_USERDATA` binding succeeded.
    *hwnd_slot
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(hwnd as isize);
    context
        .native
        .created(Some(hwnd as usize as u64), false)
        .map_err(|e| VmmError::Device(e.to_string()))?;
    // A synchronous observer may destroy its HWND before the message loop starts.
    if shared.destroyed.load(Ordering::Acquire) {
        return Ok(WindowOutcome::Closed);
    }
    fullscreen::apply(hwnd, &context)
        .map_err(|e| VmmError::Device(format!("initial fullscreen: {e}")))?;
    if shared.destroyed.load(Ordering::Acquire) {
        return Ok(WindowOutcome::Closed);
    }
    // SAFETY: `hwnd` is the live window handle created above.
    unsafe {
        ShowWindow(hwnd, SW_SHOW);
    }
    // SAFETY: `hwnd` is live and `REFRESH_TIMER_ID` is a fresh timer identifier for this window.
    let timer = unsafe { SetTimer(hwnd, REFRESH_TIMER_ID, REFRESH_INTERVAL_MS, None) };
    if timer == 0 {
        return Err(VmmError::Device(format!(
            "SetTimer failed: {}",
            io::Error::last_os_error()
        )));
    }
    shared.loop_running.store(true, Ordering::Release);
    if shared.stop.load(Ordering::Acquire) {
        shared.request_quit();
    }

    let mut msg: MSG = {
        // SAFETY: A zeroed `MSG` is valid out-parameter storage for `GetMessageW`.
        unsafe { std::mem::zeroed() }
    };
    let mut pump_error: Option<String> = None;
    loop {
        // SAFETY: `msg` is valid stack storage; a null HWND requests messages for this thread.
        let rc = unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) };
        if rc == 0 {
            break;
        }
        if rc < 0 {
            pump_error = Some(io::Error::last_os_error().to_string());
            break;
        }
        // SAFETY: `msg` was populated by `GetMessageW` and targets this thread's window.
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    shared.loop_running.store(false, Ordering::Release);
    let outcome = match context.state.try_borrow() {
        Ok(state) if state.close_requested() => WindowOutcome::Closed,
        _ if shared.stop.load(Ordering::Acquire) => WindowOutcome::Stopped,
        _ => WindowOutcome::Closed,
    };
    drop(guard);
    drop(context);
    drop(input_guard);
    shared.dispose_panic_payloads();
    if let Some(detail) = shared.fatal_error.get() {
        return Err(VmmError::Device(detail.clone()));
    }
    if let Some(detail) = pump_error {
        return Err(VmmError::Device(format!("GetMessageW failed: {detail}")));
    }
    Ok(outcome)
}
