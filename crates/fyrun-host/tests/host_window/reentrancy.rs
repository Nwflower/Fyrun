//! Win32 reentrancy (B1) and panic-isolation (B2) regression tests.

#![cfg(windows)]

use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use fyrun_host::window::{
    AgentCursorState, FrameSnapshot, WindowConfig, WindowFrameSource, WindowInputSink,
    WindowOutcome, WindowThread,
};
use fyrun_types::VmmError;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    FindWindowW, PostMessageW, SendMessageW, WM_CLOSE, WM_PAINT, WM_TIMER,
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

fn wait_for_window(title: &str, timeout: Duration) -> Option<HWND> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(hwnd) = find_window_handle(title) {
            return Some(hwnd);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    find_window_handle(title)
}

fn join_bounded(thread: WindowThread, timeout: Duration) -> Result<WindowOutcome, VmmError> {
    let (tx, rx) = mpsc::channel();
    let helper = std::thread::spawn(move || {
        drop(tx.send(thread.join()));
    });
    let received = rx
        .recv_timeout(timeout)
        .expect("window thread did not exit within timeout");
    helper.join().expect("join helper thread");
    received
}

struct ReentrantFrameSource {
    hwnd: Arc<AtomicIsize>,
    armed: Arc<AtomicBool>,
    reentered: Arc<AtomicBool>,
    calls: Arc<AtomicUsize>,
}

impl WindowFrameSource for ReentrantFrameSource {
    fn latest_frame(&self) -> Option<FrameSnapshot> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        if self.armed.load(Ordering::Acquire) && !self.reentered.swap(true, Ordering::AcqRel) {
            let raw = self.hwnd.load(Ordering::Acquire);
            if raw != 0 {
                // SAFETY: `raw` is the live test window handle until the WindowThread joins.
                unsafe {
                    SendMessageW(raw as HWND, WM_TIMER, 1, 0);
                }
            }
        }
        None
    }
}

#[test]
fn nested_wm_timer_and_paint_inside_latest_frame_are_reentrancy_safe() {
    let hwnd = Arc::new(AtomicIsize::new(0));
    let armed = Arc::new(AtomicBool::new(false));
    let reentered = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    let mut config = test_config("FyRun reentrancy test", 320, 240);
    config.frame_source = Arc::new(ReentrantFrameSource {
        hwnd: Arc::clone(&hwnd),
        armed: Arc::clone(&armed),
        reentered: Arc::clone(&reentered),
        calls: Arc::clone(&calls),
    });
    let thread = WindowThread::spawn(config).expect("spawn reentrant window");
    let raw = wait_for_window("FyRun reentrancy test", Duration::from_secs(2))
        .expect("window became visible");
    hwnd.store(raw as isize, Ordering::Release);
    // Wait until the window loop has bound GWLP_USERDATA and pumped its first timer tick.
    let deadline = Instant::now() + Duration::from_secs(2);
    while calls.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        calls.load(Ordering::Acquire) > 0,
        "window loop never ticked"
    );
    armed.store(true, Ordering::Release);
    // SAFETY: `raw` is live until `thread` is stopped and joined below.
    unsafe {
        SendMessageW(raw, WM_TIMER, 1, 0);
        SendMessageW(raw, WM_PAINT, 0, 0);
    }
    thread.stop();
    let outcome = join_bounded(thread, Duration::from_secs(3)).expect("reentrant window joins");
    assert_eq!(outcome, WindowOutcome::Stopped);
    assert!(
        reentered.load(Ordering::Acquire),
        "latest_frame never exercised nested SendMessageW"
    );
    assert!(find_window_handle("FyRun reentrancy test").is_none());
}

struct PanicFrameSource;

impl WindowFrameSource for PanicFrameSource {
    fn latest_frame(&self) -> Option<FrameSnapshot> {
        panic!("frame source exploded");
    }
}

#[test]
fn frame_source_panic_is_isolated_and_returns_err() {
    let mut config = test_config("FyRun frame panic test", 320, 240);
    config.frame_source = Arc::new(PanicFrameSource);
    let thread = WindowThread::spawn(config).expect("spawn panic frame window");
    assert!(wait_for_window("FyRun frame panic test", Duration::from_secs(2)).is_some());
    let result = join_bounded(thread, Duration::from_secs(3));
    assert!(
        matches!(&result, Err(VmmError::Device(detail)) if detail.contains("frame source exploded")),
        "expected Device error containing panic detail, got {result:?}"
    );
    assert!(find_window_handle("FyRun frame panic test").is_none());
}

#[test]
fn on_close_panic_is_isolated_and_returns_err() {
    let mut config = test_config("FyRun close panic test", 320, 240);
    config.on_close = Box::new(|| panic!("on_close exploded"));
    let thread = WindowThread::spawn(config).expect("spawn panic close window");
    let raw = wait_for_window("FyRun close panic test", Duration::from_secs(2))
        .expect("window became visible");
    // SAFETY: `raw` is live until `thread` exits after processing WM_CLOSE.
    unsafe {
        PostMessageW(raw, WM_CLOSE, 0, 0);
    }
    let result = join_bounded(thread, Duration::from_secs(3));
    assert!(
        matches!(&result, Err(VmmError::Device(detail)) if detail.contains("on_close exploded")),
        "expected Device error containing panic detail, got {result:?}"
    );
    assert!(find_window_handle("FyRun close panic test").is_none());
}

struct PanickingPayload(Arc<AtomicUsize>);

impl Drop for PanickingPayload {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
        panic!("payload drop exploded");
    }
}

struct PanicAnyFrameSource {
    drops: Arc<AtomicUsize>,
}

impl WindowFrameSource for PanicAnyFrameSource {
    fn latest_frame(&self) -> Option<FrameSnapshot> {
        std::panic::panic_any(PanickingPayload(Arc::clone(&self.drops)));
    }
}

#[test]
fn non_string_panic_payload_in_latest_frame_is_contained_and_reclaimed() {
    let drops = Arc::new(AtomicUsize::new(0));
    let mut config = test_config("FyRun payload frame panic test", 320, 240);
    config.frame_source = Arc::new(PanicAnyFrameSource {
        drops: Arc::clone(&drops),
    });
    let thread = WindowThread::spawn(config).expect("spawn payload frame panic window");
    assert!(wait_for_window("FyRun payload frame panic test", Duration::from_secs(2)).is_some());
    let result = join_bounded(thread, Duration::from_secs(3));
    assert!(
        matches!(&result, Err(VmmError::Device(detail)) if detail.contains("non-string panic payload")),
        "expected Device error for non-string payload, got {result:?}"
    );
    assert_eq!(
        drops.load(Ordering::SeqCst),
        1,
        "stashed panic payload must be dropped exactly once outside the FFI boundary"
    );
    assert!(find_window_handle("FyRun payload frame panic test").is_none());
}

#[test]
fn non_string_panic_payload_in_on_close_is_contained_and_reclaimed() {
    let drops = Arc::new(AtomicUsize::new(0));
    let drops_for_close = Arc::clone(&drops);
    let mut config = test_config("FyRun payload close panic test", 320, 240);
    config.on_close = Box::new(move || {
        std::panic::panic_any(PanickingPayload(Arc::clone(&drops_for_close)));
    });
    let thread = WindowThread::spawn(config).expect("spawn payload close panic window");
    let raw = wait_for_window("FyRun payload close panic test", Duration::from_secs(2))
        .expect("window became visible");
    // SAFETY: `raw` is live until `thread` exits after processing WM_CLOSE.
    unsafe {
        PostMessageW(raw, WM_CLOSE, 0, 0);
    }
    let result = join_bounded(thread, Duration::from_secs(3));
    assert!(
        matches!(&result, Err(VmmError::Device(detail)) if detail.contains("non-string panic payload")),
        "expected Device error for non-string payload, got {result:?}"
    );
    assert_eq!(
        drops.load(Ordering::SeqCst),
        1,
        "stashed panic payload must be dropped exactly once outside the FFI boundary"
    );
    assert!(find_window_handle("FyRun payload close panic test").is_none());
}
