//! B3 regression: a pre-existing window class with a foreign window procedure must be rejected.

#![cfg(windows)]

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fyrun_host::window::{
    AgentCursorState, FrameSnapshot, WindowConfig, WindowFrameSource, WindowInputSink, WindowThread,
};
use fyrun_types::VmmError;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, FindWindowW, RegisterClassW, WNDCLASSW,
};

struct NullFrameSource;

impl WindowFrameSource for NullFrameSource {
    fn latest_frame(&self) -> Option<FrameSnapshot> {
        None
    }
}

struct NullInputSink;

impl WindowInputSink for NullInputSink {
    fn pointer(&self, _x: u32, _y: u32, _buttons: u8) {}
    fn scroll(&self, _delta: i32) {}
    fn key(&self, _evdev_code: u16, _pressed: bool) {}
}

fn test_config(title: &str, width: u32, height: u32) -> WindowConfig {
    WindowConfig {
        title: title.to_string(),
        initial_width: width,
        initial_height: height,
        frame_source: Arc::new(NullFrameSource),
        input_sink: Arc::new(NullInputSink),
        agent_cursor: Arc::new(Mutex::new(AgentCursorState::default())),
        stop: Arc::new(AtomicBool::new(false)),
        on_close: Box::new(|| {}),
    }
}

fn find_window_handle(title: &str) -> Option<HWND> {
    let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: `wide` is a NUL-terminated UTF-16 string and a null class filter is valid.
    let hwnd = unsafe { FindWindowW(std::ptr::null(), wide.as_ptr()) };
    (!hwnd.is_null()).then_some(hwnd)
}

unsafe extern "system" fn foreign_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: `DefWindowProcW` handles default processing for a live window handle.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn register_foreign_class() {
    let wide: Vec<u16> = "FyRunHostWindowV1"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: A null module name requests the current executable image handle.
    let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
    assert!(!hinstance.is_null());
    let wc = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(foreign_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: std::ptr::null_mut(),
        hCursor: std::ptr::null_mut(),
        hbrBackground: std::ptr::null_mut(),
        lpszMenuName: std::ptr::null(),
        lpszClassName: wide.as_ptr(),
    };
    // SAFETY: `wc` is fully initialized and `wide` outlives the registration call.
    let atom = unsafe { RegisterClassW(&wc) };
    assert_ne!(atom, 0, "failed to pre-register the foreign window class");
}

#[test]
fn rejects_preexisting_class_with_different_wnd_proc() {
    register_foreign_class();

    let title = "FyRun class conflict direct";
    let result = fyrun_host::window::run_display_window(test_config(title, 320, 240));
    assert!(
        matches!(&result, Err(VmmError::Device(detail)) if detail.contains("different window procedure")),
        "expected class conflict error, got {result:?}"
    );
    assert!(find_window_handle(title).is_none());

    let title2 = "FyRun class conflict thread";
    let thread = WindowThread::spawn(test_config(title2, 320, 240)).expect("spawn window thread");
    let result2 = thread.join();
    assert!(
        matches!(&result2, Err(VmmError::Device(detail)) if detail.contains("different window procedure")),
        "expected class conflict error from join, got {result2:?}"
    );
    // Give any (incorrectly) created window a chance to appear before asserting absence.
    let deadline = Instant::now() + Duration::from_millis(50);
    while Instant::now() < deadline {
        assert!(find_window_handle(title2).is_none());
        std::thread::sleep(Duration::from_millis(5));
    }
}
