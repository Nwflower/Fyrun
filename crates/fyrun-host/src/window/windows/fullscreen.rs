//! Borderless transitions on the HWND owner thread. Win32 can dispatch
//! nested messages while changing styles, so no borrow spans a system call.
use super::state::WindowContext;
use std::io;
use windows_sys::Win32::Foundation::{GetLastError, HWND, SetLastError};
use windows_sys::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GWL_EXSTYLE, GWL_STYLE, GetWindowLongW, GetWindowPlacement, SWP_FRAMECHANGED, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetWindowLongW, SetWindowPlacement, SetWindowPos,
    WINDOWPLACEMENT, WS_POPUP, WS_VISIBLE,
};

#[derive(Clone, Copy)]
pub(super) struct Placement {
    style: i32,
    extended: i32,
    position: WINDOWPLACEMENT,
}

fn style(hwnd: HWND, index: i32, value: Option<i32>) -> io::Result<i32> {
    // SAFETY: The owning UI thread uses only GWL_STYLE and GWL_EXSTYLE on its HWND.
    // Both APIs can return zero on success, so clear and check the thread error.
    unsafe {
        SetLastError(0);
        let old = match value {
            Some(value) => SetWindowLongW(hwnd, index, value),
            None => GetWindowLongW(hwnd, index),
        };
        let err = GetLastError();
        if old == 0 && err != 0 {
            return Err(io::Error::from_raw_os_error(err as i32));
        }
        Ok(old)
    }
}

fn enter(hwnd: HWND) -> io::Result<Placement> {
    let mut position = WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: Both output structures have their ABI sizes and live writable storage.
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if monitor.is_null()
            || GetMonitorInfoW(monitor, &mut info) == 0
            || GetWindowPlacement(hwnd, &mut position) == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    let saved = Placement {
        style: style(hwnd, GWL_STYLE, None)?,
        extended: style(hwnd, GWL_EXSTYLE, None)?,
        position,
    };
    style(hwnd, GWL_STYLE, Some((WS_POPUP | WS_VISIBLE) as i32))?;
    let r = info.rcMonitor;
    // SAFETY: The live HWND is moved to its monitor rectangle without changing Z order.
    if unsafe {
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_NOZORDER,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(saved)
}

fn restore(hwnd: HWND, saved: Placement) -> io::Result<()> {
    style(hwnd, GWL_STYLE, Some(saved.style))?;
    style(hwnd, GWL_EXSTYLE, Some(saved.extended))?;
    // SAFETY: The saved placement belongs to this same live HWND. The final
    // frame refresh preserves the placement, visibility and Z order.
    unsafe {
        if SetWindowPlacement(hwnd, &saved.position) == 0
            || SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                0,
                0,
                0,
                0,
                SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOMOVE | SWP_NOSIZE,
            ) == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

pub(super) fn apply(hwnd: HWND, ctx: &WindowContext) -> io::Result<()> {
    let enabled = ctx.native.requested();
    let saved = ctx.placement.get();
    if enabled == saved.is_some() || ctx.transitioning.replace(true) {
        return Ok(());
    }
    let result = match saved {
        None => enter(hwnd).map(Some),
        Some(saved) => restore(hwnd, saved).map(|()| None),
    };
    ctx.transitioning.set(false);
    ctx.placement.set(result?);
    ctx.native.fullscreen(enabled);
    Ok(())
}
