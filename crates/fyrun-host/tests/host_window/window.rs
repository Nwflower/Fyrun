//! Integration tests for `fyrun_host::window`: legacy cursor/overlay/input parity plus Win32
//! `WindowThread` lifecycle and Linux headless fallback contracts.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fyrun_host::window::cursor::AGENT_CURSOR_TTL_MS;
use fyrun_host::window::{
    AgentCursorOverlay, AgentCursorState, FrameDedup, FrameSnapshot, TABLET_ABS_MAX, WindowConfig,
    WindowFrameSource, WindowInputSink, WindowOutcome, WindowThread, blend_pixel_bgra,
    draw_agent_cursor_bgra, rgba_to_bgra, scale_client_to_tablet, win32_lparam_to_evdev,
};
use fyrun_types::VmmError;

#[cfg(windows)]
use std::sync::atomic::{AtomicUsize, Ordering};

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

#[test]
fn agent_virtual_cursor_hover_isolation_and_user_override() {
    let mut st = AgentCursorState::default();
    let t0 = Instant::now();

    // Unfocused window always suppresses bare hover.
    assert!(st.should_suppress_window_hover(false, 0, t0));
    // Focused window with no agent activity allows hover.
    assert!(!st.should_suppress_window_hover(true, 0, t0));

    // Agent clicks at center -> virtual cursor visible and hover suppressed during guard window.
    st.record_agent_pointer(16384, 16384, 1, t0);
    assert!(st.should_suppress_window_hover(true, 0, t0));
    let overlay = st.visible_overlay(t0).expect("overlay visible after click");
    assert!(overlay.ripple.is_some());

    // Agent releases button -> hover stays guarded briefly, then yields after guard window.
    let t1 = t0 + Duration::from_millis(50);
    st.record_agent_pointer(16384, 16384, 0, t1);
    assert!(st.should_suppress_window_hover(true, 0, t1 + Duration::from_millis(200)));
    assert!(!st.should_suppress_window_hover(true, 0, t1 + Duration::from_millis(700)));

    // Explicit user click immediately overrides agent guard and hides virtual cursor.
    st.record_agent_pointer(20000, 20000, 1, t1);
    st.record_user_action(t1 + Duration::from_millis(10));
    assert!(!st.should_suppress_window_hover(true, 0, t1 + Duration::from_millis(20)));
    assert!(st.visible_overlay(t1 + Duration::from_millis(20)).is_none());

    // Active user drag is never suppressed even while unfocused.
    assert!(!st.should_suppress_window_hover(false, 1, t1 + Duration::from_millis(20)));

    // Virtual cursor auto-fades after TTL.
    st.record_agent_pointer(8000, 8000, 0, t1);
    assert!(
        st.visible_overlay(t1 + Duration::from_millis(AGENT_CURSOR_TTL_MS + 10))
            .is_none()
    );
}

#[test]
fn deferred_user_action_does_not_override_newer_agent_pointer() {
    let t0 = Instant::now();
    let mut st = AgentCursorState::default();

    // No agent activity yet: the deferred user action applies.
    st.record_user_action_if_newer(t0);
    assert_eq!(
        st.user_override_until,
        Some(t0 + Duration::from_millis(3000))
    );

    // A newer agent pointer event invalidates an older cached user timestamp.
    let mut st = AgentCursorState::default();
    let t1 = t0 + Duration::from_millis(100);
    st.record_agent_pointer(16384, 16384, 1, t1);
    st.record_user_action_if_newer(t0);
    assert!(st.user_override_until.is_none());
    assert_eq!(st.buttons, 1);
    assert!(st.visible_overlay(t1).is_some());

    // Equal or newer timestamps still apply the user override.
    st.record_user_action_if_newer(t1);
    assert_eq!(
        st.user_override_until,
        Some(t1 + Duration::from_millis(3000))
    );
    assert_eq!(st.buttons, 0);
    assert!(st.visible_overlay(t1).is_none());

    let mut st = AgentCursorState::default();
    st.record_agent_pointer(16384, 16384, 1, t1);
    let t2 = t1 + Duration::from_millis(1);
    st.record_user_action_if_newer(t2);
    assert_eq!(
        st.user_override_until,
        Some(t2 + Duration::from_millis(3000))
    );
    assert_eq!(st.buttons, 0);
}

#[test]
fn draw_agent_cursor_bgra_renders_without_panicking_at_edges() {
    let mut buf = vec![0u8; 64 * 64 * 4];
    draw_agent_cursor_bgra(
        &mut buf,
        64,
        64,
        AgentCursorOverlay {
            x: 16384,
            y: 16384,
            pressed: true,
            alpha: 1.0,
            ripple: Some(0.3),
        },
    );
    assert!(buf.iter().any(|&v| v > 0));
    // Edge coordinates must stay in-bounds.
    draw_agent_cursor_bgra(
        &mut buf,
        64,
        64,
        AgentCursorOverlay {
            x: TABLET_ABS_MAX,
            y: TABLET_ABS_MAX,
            pressed: false,
            alpha: 0.8,
            ripple: Some(0.9),
        },
    );
    // Zero-sized targets and out-of-bounds blends are ignored without panicking.
    let mut empty = Vec::new();
    draw_agent_cursor_bgra(
        &mut empty,
        0,
        0,
        AgentCursorOverlay {
            x: 0,
            y: 0,
            pressed: false,
            alpha: 1.0,
            ripple: Some(0.5),
        },
    );
    assert!(empty.is_empty());
    blend_pixel_bgra(&mut buf, 64, 64, -1, 10, [255, 0, 0], 1.0);
    blend_pixel_bgra(&mut buf, 64, 64, 10, 64, [255, 0, 0], 1.0);
    blend_pixel_bgra(&mut buf, 64, 64, 10, 10, [255, 0, 0], 0.0);
    blend_pixel_bgra(&mut buf, 64, 64, 0, 0, [10, 20, 30], 1.0);
    assert_eq!(&buf[..4], &[10, 20, 30, 0xFF]);
}

#[test]
fn maps_win32_scancodes_to_linux_evdev() {
    assert_eq!(win32_lparam_to_evdev(0x1C << 16), Some(28));
    assert_eq!(win32_lparam_to_evdev((0x48 << 16) | (1 << 24)), Some(103));
    assert_eq!(win32_lparam_to_evdev(0x39 << 16), Some(57));
    assert_eq!(win32_lparam_to_evdev(0), None);
    assert_eq!(win32_lparam_to_evdev((0x5B << 16) | (1 << 24)), Some(125));
    assert_eq!(win32_lparam_to_evdev(0x90 << 16), None);
}

#[test]
fn scales_client_coords_into_tablet_range() {
    assert_eq!(scale_client_to_tablet(0, 0, 1280, 720), (0, 0));
    assert_eq!(scale_client_to_tablet(640, 360, 1280, 720), (16383, 16383));
    let (x, y) = scale_client_to_tablet(1279, 719, 1280, 720);
    assert!(x <= TABLET_ABS_MAX && x > 32700);
    assert!(y <= TABLET_ABS_MAX && y > 32700);
    assert_eq!(scale_client_to_tablet(-5, -5, 0, 0), (0, 0));
    assert_eq!(scale_client_to_tablet(9999, 9999, 1, 1), (0, 0));
}

#[test]
fn rgba_to_bgra_converts_and_generation_dedup_skips_repeats() {
    let mut out = Vec::new();
    let rgba = vec![10, 20, 30, 40, 50, 60, 70, 80];
    assert!(rgba_to_bgra(&rgba, 2, 1, &mut out));
    assert_eq!(out, vec![30, 20, 10, 255, 70, 60, 50, 255]);
    assert!(!rgba_to_bgra(&rgba, 0, 1, &mut out));
    assert!(!rgba_to_bgra(&rgba, 1, 0, &mut out));
    let before = out.clone();
    assert!(!rgba_to_bgra(&rgba[..7], 2, 1, &mut out));
    assert_eq!(out, before);

    let mut dedup = FrameDedup::new();
    assert!(dedup.should_convert(7, 2, 1));
    dedup.mark_converted(7, 2, 1);
    assert!(!dedup.should_convert(7, 2, 1));
    assert!(dedup.should_convert(8, 2, 1));
    assert!(dedup.should_convert(7, 3, 1));
    assert!(dedup.should_convert(7, 2, 2));
    dedup.mark_converted(8, 2, 1);
    assert!(!dedup.should_convert(8, 2, 1));
}

#[test]
fn window_config_rejects_zero_dimensions() {
    for (w, h) in [(0, 720), (1280, 0), (0, 0)] {
        let err = match fyrun_host::window::run_display_window(test_config("zero", w, h)) {
            Ok(outcome) => panic!("expected InvalidConfig, got {outcome:?}"),
            Err(err) => err,
        };
        assert!(matches!(err, VmmError::InvalidConfig(_)));
        let spawn_err = match WindowThread::spawn(test_config("zero", w, h)) {
            Ok(_) => panic!("expected InvalidConfig from WindowThread::spawn"),
            Err(err) => err,
        };
        assert!(matches!(spawn_err, VmmError::InvalidConfig(_)));
    }
    let overflow = WindowConfig {
        initial_width: u32::MAX,
        ..test_config("overflow", 1, 1)
    };
    assert!(matches!(
        fyrun_host::window::run_display_window(overflow),
        Err(VmmError::InvalidConfig(_))
    ));
}

fn assert_send<T: Send>() {}
fn assert_send_sync<T: Send + Sync>() {}

#[test]
fn window_types_are_send_and_sync() {
    assert_send::<WindowThread>();
    assert_send::<WindowConfig>();
    assert_send_sync::<AgentCursorState>();
    assert_send_sync::<fyrun_host::window::AsyncInputQueue>();
}

#[cfg(windows)]
fn find_window_by_title(title: &str) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::FindWindowW;
    let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: `wide` is a NUL-terminated UTF-16 string and a null class filter is valid.
    !unsafe { FindWindowW(std::ptr::null(), wide.as_ptr()) }.is_null()
}

#[cfg(windows)]
fn wait_for_window(title: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if find_window_by_title(title) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    find_window_by_title(title)
}

#[cfg(windows)]
#[test]
fn window_thread_spawn_stop_join_is_bounded_and_leak_free() {
    // 1. Immediate stop after spawn must always resolve to `Stopped` quickly.
    let title = format!("FyRun host window stop test {}", std::process::id());
    let closed = Arc::new(AtomicUsize::new(0));
    let closed_flag = Arc::clone(&closed);
    let mut config = test_config(&title, 640, 480);
    config.on_close = Box::new(move || {
        closed_flag.fetch_add(1, Ordering::SeqCst);
    });
    let thread = WindowThread::spawn(config).expect("spawn window thread");
    thread.stop();
    let started = Instant::now();
    let outcome = thread.join().expect("join window thread");
    assert_eq!(outcome, WindowOutcome::Stopped);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "teardown took {:?}",
        started.elapsed()
    );
    assert_eq!(
        closed.load(Ordering::SeqCst),
        0,
        "stop wakeup must not invoke on_close"
    );
    assert!(!find_window_by_title(&title), "HWND leaked after join");

    // 2. A live window must appear and tear down immediately on stop (WM_APP+1 wakeup).
    let title2 = format!("FyRun host window live test {}", std::process::id());
    let thread2 = WindowThread::spawn(test_config(&title2, 640, 480)).expect("spawn live window");
    assert!(
        wait_for_window(&title2, Duration::from_secs(2)),
        "window never became visible"
    );
    let started2 = Instant::now();
    thread2.stop();
    let outcome2 = thread2.join().expect("join live window");
    assert_eq!(outcome2, WindowOutcome::Stopped);
    assert!(
        started2.elapsed() < Duration::from_secs(2),
        "live teardown took {:?}",
        started2.elapsed()
    );
    assert!(
        !find_window_by_title(&title2),
        "HWND leaked after live join"
    );

    // 3. Dropping an unjoined WindowThread stops and joins without leaking the HWND.
    let title3 = format!("FyRun host window drop test {}", std::process::id());
    let thread3 = WindowThread::spawn(test_config(&title3, 640, 480)).expect("spawn drop window");
    assert!(
        wait_for_window(&title3, Duration::from_secs(2)),
        "drop-test window never became visible"
    );
    drop(thread3);
    assert!(
        !find_window_by_title(&title3),
        "HWND leaked after WindowThread drop"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn linux_backend_reports_headless_unavailable() {
    let outcome = fyrun_host::window::run_display_window(test_config("linux-headless", 640, 480))
        .expect("linux headless fallback is not an error");
    assert_eq!(
        outcome,
        WindowOutcome::HeadlessUnavailable {
            reason: "linux native window backend unavailable"
        }
    );
    let thread = WindowThread::spawn(test_config("linux-headless-thread", 640, 480))
        .expect("spawn linux headless window thread");
    thread.stop();
    let joined = thread.join().expect("join linux headless window thread");
    assert_eq!(
        joined,
        WindowOutcome::HeadlessUnavailable {
            reason: "linux native window backend unavailable"
        }
    );
}
