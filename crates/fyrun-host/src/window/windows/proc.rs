//! Window procedure ABI boundary and message dispatch for the Win32 display window.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::Ordering;
use std::time::Instant;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::InvalidateRect;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, GWLP_USERDATA, GetClientRect, GetForegroundWindow, GetWindowLongPtrW,
    KillTimer, SetWindowLongPtrW, WM_CLOSE, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_KEYUP,
    WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_PAINT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER,
};

use super::super::input::{UiInputEvent, scale_client_to_tablet, win32_lparam_to_evdev};
use super::state::{WindowContext, paint_window, sync_and_present};
use super::{REFRESH_TIMER_ID, WM_APP_FULLSCREEN, WM_APP_STOP, fullscreen};

fn client_to_tablet(hwnd: HWND, lparam: LPARAM) -> (u32, u32) {
    let x = (lparam & 0xFFFF) as i16 as i32;
    let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 1,
        bottom: 1,
    };
    // SAFETY: `hwnd` is live and `rect` is valid stack storage.
    unsafe {
        GetClientRect(hwnd, &mut rect);
    }
    scale_client_to_tablet(x, y, rect.right - rect.left, rect.bottom - rect.top)
}

fn handle_mouse_move(hwnd: HWND, ctx: &WindowContext, lparam: LPARAM) {
    // SAFETY: `GetForegroundWindow` is a stateless query returning the foreground HWND.
    let focused = unsafe { GetForegroundWindow() } == hwnd;
    let (tx, ty) = client_to_tablet(hwnd, lparam);
    let now = Instant::now();
    let Ok(mut state) = ctx.state.try_borrow_mut() else {
        return;
    };
    state.flush_pending_user_action();
    let buttons = state.buttons;
    let suppress = if state.pending_user_action.is_some() {
        // A deferred user action is still waiting on the cursor mutex: treat it as recent.
        false
    } else {
        state
            .agent_cursor
            .try_lock()
            .map(|cursor| cursor.should_suppress_window_hover(focused, buttons, now))
            .unwrap_or(false)
    };
    if !suppress {
        state.input.push(UiInputEvent::Pointer {
            x: tx,
            y: ty,
            buttons,
        });
    }
}

fn handle_button(hwnd: HWND, ctx: &WindowContext, lparam: LPARAM, bit: u8, pressed: bool) {
    let (tx, ty) = client_to_tablet(hwnd, lparam);
    let now = Instant::now();
    let Ok(mut state) = ctx.state.try_borrow_mut() else {
        return;
    };
    state.flush_pending_user_action();
    if pressed {
        state.notify_user_action(now);
        state.buttons |= bit;
    } else {
        state.buttons &= !bit;
    }
    let buttons = state.buttons;
    state.input.push(UiInputEvent::Button {
        x: tx,
        y: ty,
        buttons,
    });
}

fn handle_wheel(ctx: &WindowContext, wparam: WPARAM) {
    let now = Instant::now();
    let Ok(mut state) = ctx.state.try_borrow_mut() else {
        return;
    };
    state.flush_pending_user_action();
    state.notify_user_action(now);
    let wheel_delta = ((wparam >> 16) & 0xFFFF) as i16;
    let steps = i32::from(wheel_delta) / 120;
    if steps != 0 {
        state.input.push(UiInputEvent::Scroll(steps));
    }
}

fn handle_key(ctx: &WindowContext, wparam: WPARAM, lparam: LPARAM, pressed: bool) {
    // VK_PAUSE shares its unextended scan code with NumLock.
    let code = if wparam == 0x13 {
        Some(119)
    } else {
        win32_lparam_to_evdev(lparam)
    };
    if let Some(code) = code {
        if ctx.native.intercept(code, pressed) {
            return;
        }
        ctx.native.input.push(UiInputEvent::Key { code, pressed });
    }
    let Ok(mut state) = ctx.state.try_borrow_mut() else {
        return;
    };
    state.flush_pending_user_action();
    if pressed {
        state.notify_user_action(Instant::now());
    }
}

fn handle_close(ctx: &WindowContext) {
    let callback = {
        let Ok(mut state) = ctx.state.try_borrow_mut() else {
            return;
        };
        state.on_close_callback()
    };
    // `on_close` runs with no borrow held; a reentrant `WM_CLOSE` sees no callback to invoke.
    if let Some(mut callback) = callback {
        callback();
        if let Ok(mut state) = ctx.state.try_borrow_mut() {
            state.restore_on_close(callback);
        }
    }
}

fn handle_destroy(hwnd: HWND, ctx: &WindowContext) {
    ctx.shared.destroyed.store(true, Ordering::Release);
    // SAFETY: `hwnd` is being destroyed on its owning thread; `KillTimer` is valid during WM_DESTROY.
    unsafe {
        KillTimer(hwnd, REFRESH_TIMER_ID);
    }
    // Posts WM_QUIT only while the loop is running and no quit was already posted (B4).
    ctx.shared.request_quit();
    *ctx.shared
        .hwnd_slot
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    // SAFETY: `hwnd` is still valid during `WM_DESTROY`; clearing `GWLP_USERDATA` before the
    // pinned `WindowContext` drops guarantees no later message dereferences it.
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
    }
    ctx.native.destroyed();
}

fn handle_message(
    hwnd: HWND,
    ctx: &WindowContext,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => 1,
        WM_KILLFOCUS => {
            ctx.native.reset_hotkey();
            ctx.native.input.reset_keys();
            0
        }
        WM_APP_FULLSCREEN | WM_TIMER if msg == WM_APP_FULLSCREEN || wparam == REFRESH_TIMER_ID => {
            if ctx.shared.stop.load(Ordering::Acquire) {
                ctx.shared.request_quit();
                return 0;
            }
            if let Err(err) = fullscreen::apply(hwnd, ctx) {
                ctx.shared
                    .record_fatal(format!("fullscreen transition: {err}"));
                ctx.shared.request_quit();
                return 0;
            }
            if msg == WM_TIMER && sync_and_present(ctx) {
                // SAFETY: `hwnd` is live and a null `RECT` invalidates the whole client area.
                if unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) } == 0 {
                    ctx.shared.record_fatal(format!(
                        "InvalidateRect: {}",
                        std::io::Error::last_os_error()
                    ));
                    ctx.shared.request_quit();
                }
            }
            0
        }
        WM_APP_STOP => {
            if ctx.shared.stop.load(Ordering::Acquire) {
                ctx.shared.request_quit();
            }
            0
        }
        WM_PAINT => {
            paint_window(hwnd, ctx);
            0
        }
        WM_MOUSEMOVE => {
            handle_mouse_move(hwnd, ctx, lparam);
            0
        }
        WM_LBUTTONDOWN => {
            handle_button(hwnd, ctx, lparam, 1, true);
            0
        }
        WM_LBUTTONUP => {
            handle_button(hwnd, ctx, lparam, 1, false);
            0
        }
        WM_RBUTTONDOWN => {
            handle_button(hwnd, ctx, lparam, 2, true);
            0
        }
        WM_RBUTTONUP => {
            handle_button(hwnd, ctx, lparam, 2, false);
            0
        }
        WM_MBUTTONDOWN => {
            handle_button(hwnd, ctx, lparam, 4, true);
            0
        }
        WM_MBUTTONUP => {
            handle_button(hwnd, ctx, lparam, 4, false);
            0
        }
        WM_MOUSEWHEEL => {
            handle_wheel(ctx, wparam);
            0
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            handle_key(ctx, wparam, lparam, true);
            0
        }
        WM_KEYUP | WM_SYSKEYUP => {
            handle_key(ctx, wparam, lparam, false);
            0
        }
        WM_CLOSE => {
            handle_close(ctx);
            0
        }
        WM_DESTROY => {
            handle_destroy(hwnd, ctx);
            0
        }
        _ => {
            // SAFETY: `DefWindowProcW` handles all unhandled messages for a live window.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

/// Window procedure bound to `WNDCLASSW`; Win32 invokes it on the window's owning thread.
///
/// # Safety
///
/// `hwnd` must be live and its `GWLP_USERDATA` either null or a pointer to a pinned
/// [`WindowContext`] owned by the window thread.
pub(super) unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: `GetWindowLongPtrW` reads the per-window `GWLP_USERDATA` slot; null means unbound.
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const WindowContext;
    if ptr.is_null() {
        // SAFETY: `DefWindowProcW` handles default processing for an unbound window handle.
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    // SAFETY: `ptr` points to the pinned `WindowContext` owned by this thread; it is cleared
    // from `GWLP_USERDATA` in `WM_DESTROY` before the allocation drops. The shared reference
    // never forms an aliasing `&mut WindowState`; mutable access is checked at runtime by the
    // `RefCell` and never spans external callbacks or reentrant Win32 calls.
    let ctx = unsafe { &*ptr };
    match catch_unwind(AssertUnwindSafe(|| {
        handle_message(hwnd, ctx, msg, wparam, lparam)
    })) {
        Ok(result) => result,
        Err(payload) => {
            ctx.shared.record_panic("window callback panicked", payload);
            ctx.shared.request_quit();
            0
        }
    }
}
