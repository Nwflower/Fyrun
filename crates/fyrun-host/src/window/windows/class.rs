//! Versioned Win32 window class verification and window creation.

use std::io;

use fyrun_types::VmmError;
use windows_sys::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRect, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, CreateWindowExW, GetClassInfoW,
    IDC_ARROW, LoadCursorW, LoadIconW, RegisterClassW, WNDCLASSW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

use super::proc::wnd_proc;

/// Versioned window class name owned by `fyrun-host`.
pub(super) const WINDOW_CLASS_NAME: &str = "FyRunHostWindowV1";
/// Icon resource that the `fyrun` executable embeds (`crates/fyrun/build.rs`).
const ICON_RESOURCE_ID: usize = 1;
const ERROR_CLASS_ALREADY_EXISTS: i32 = 1410;

/// Registers the window class once, or verifies that an existing class uses our `wnd_proc`.
///
/// A pre-existing class with the same name but a different window procedure is rejected before
/// any window is created or `GWLP_USERDATA` is written.
pub(super) fn ensure_window_class(
    hinstance: HINSTANCE,
    class_name: &[u16],
) -> Result<(), VmmError> {
    // SAFETY: `LoadCursorW` with a null instance and `IDC_ARROW` returns the shared system arrow.
    let hcursor = unsafe { LoadCursorW(std::ptr::null_mut(), IDC_ARROW) };
    // SAFETY: `hinstance` is the running module and the name is an integer resource ID. An executable
    // without that resource yields null, which gives the window the system default icon.
    let hicon = unsafe { LoadIconW(hinstance, std::ptr::without_provenance(ICON_RESOURCE_ID)) };
    let wc = WNDCLASSW {
        // Rescale the cached frame even when a shrink exposes no new pixels.
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: hicon,
        hCursor: hcursor,
        hbrBackground: std::ptr::null_mut(),
        lpszMenuName: std::ptr::null(),
        lpszClassName: class_name.as_ptr(),
    };
    // SAFETY: `wc` is fully initialized and all pointer fields reference live buffers or system resources.
    let atom = unsafe { RegisterClassW(&wc) };
    if atom != 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() != Some(ERROR_CLASS_ALREADY_EXISTS) {
        return Err(VmmError::Device(format!("RegisterClassW failed: {err}")));
    }
    // SAFETY: A zeroed `WNDCLASSW` is valid out-parameter storage for `GetClassInfoW`.
    let mut existing: WNDCLASSW = unsafe { std::mem::zeroed() };
    // SAFETY: `hinstance` and `class_name` are valid; `existing` is valid stack storage.
    if unsafe { GetClassInfoW(hinstance, class_name.as_ptr(), &mut existing) } == 0 {
        return Err(VmmError::Device(format!(
            "GetClassInfoW failed for existing class: {}",
            io::Error::last_os_error()
        )));
    }
    let our_proc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT = wnd_proc;
    let matches_proc = match existing.lpfnWndProc {
        Some(existing_proc) => std::ptr::fn_addr_eq(existing_proc, our_proc),
        None => false,
    };
    if !matches_proc {
        return Err(VmmError::Device(format!(
            "window class '{WINDOW_CLASS_NAME}' already registered with a different window procedure"
        )));
    }
    Ok(())
}

/// Creates the top-level window after the class has been verified.
pub(super) fn create_window(
    class_name: &[u16],
    win_title: &[u16],
    hinstance: HINSTANCE,
    client_w: i32,
    client_h: i32,
) -> HWND {
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: client_w,
        bottom: client_h,
    };
    // SAFETY: `rect` is valid stack storage and WS_OVERLAPPEDWINDOW is a documented style mask.
    unsafe {
        AdjustWindowRect(&mut rect, WS_OVERLAPPEDWINDOW, 0);
    }
    // SAFETY: All class/title strings are NUL-terminated UTF-16 buffers that outlive the call,
    // and null parent/menu/param pointers request a top-level window.
    unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            win_title.as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            rect.right - rect.left,
            rect.bottom - rect.top,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        )
    }
}
