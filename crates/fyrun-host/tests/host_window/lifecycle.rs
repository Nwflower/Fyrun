//! Win32 lifecycle regressions: B4 WM_QUIT hygiene, B5 non-blocking cursor lock, N3 worker panic.

#![cfg(windows)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use fyrun_host::window::{
    AgentCursorState, FrameSnapshot, WindowConfig, WindowFrameSource, WindowInputSink,
    WindowOutcome, WindowThread,
};
use fyrun_types::VmmError;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    FindWindowW, MSG, PM_NOREMOVE, PeekMessageW, PostMessageW, SendMessageW, WM_KEYDOWN, WM_QUIT,
    WM_TIMER,
};

struct NullFrameSource;

impl WindowFrameSource for NullFrameSource {
    fn latest_frame(&self) -> Option<FrameSnapshot> {
        None
    }
}

struct ReadyFrameSource {
    ready: Arc<AtomicBool>,
}

impl WindowFrameSource for ReadyFrameSource {
    fn latest_frame(&self) -> Option<FrameSnapshot> {
        self.ready.store(true, Ordering::Release);
        None
    }
}

struct NestedCallSource {
    nested: Mutex<Option<WindowConfig>>,
    result: Arc<Mutex<Option<Result<WindowOutcome, VmmError>>>>,
}

impl WindowFrameSource for NestedCallSource {
    fn latest_frame(&self) -> Option<FrameSnapshot> {
        let nested = self
            .nested
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(nested) = nested {
            let result = fyrun_host::window::run_display_window(nested);
            *self
                .result
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(result);
        }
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

fn assert_no_stale_quit(round: usize) {
    let mut msg: MSG = {
        // SAFETY: A zeroed `MSG` is valid out-parameter storage for `PeekMessageW`.
        unsafe { std::mem::zeroed() }
    };
    // SAFETY: `msg` is valid stack storage; a null HWND filters this thread's WM_QUIT only.
    let stale = unsafe {
        PeekMessageW(
            &mut msg,
            std::ptr::null_mut(),
            WM_QUIT,
            WM_QUIT,
            PM_NOREMOVE,
        )
    };
    assert_eq!(stale, 0, "stale WM_QUIT remained after run {round}");
}

#[test]
fn consecutive_same_thread_runs_leave_no_stale_wm_quit() {
    for round in 0..2 {
        let title = format!("FyRun double run {round}");
        let helper_title = title.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_for_helper = Arc::clone(&stop);
        let mut config = test_config(&title, 320, 240);
        config.stop = Arc::clone(&stop);
        let helper = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if find_window_handle(&helper_title).is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            stop_for_helper.store(true, Ordering::Release);
        });
        let outcome = fyrun_host::window::run_display_window(config).expect("run_display_window");
        helper.join().expect("join stop helper");
        assert_eq!(outcome, WindowOutcome::Stopped, "round {round}");
        assert!(
            find_window_handle(&title).is_none(),
            "window leaked round {round}"
        );
        assert_no_stale_quit(round);
    }
}

#[test]
fn nested_run_display_window_on_same_thread_is_rejected_without_deadlock() {
    let result_slot: Arc<Mutex<Option<Result<WindowOutcome, VmmError>>>> =
        Arc::new(Mutex::new(None));
    let title = "FyRun nested loop test";
    let mut config = test_config(title, 320, 240);
    config.frame_source = Arc::new(NestedCallSource {
        nested: Mutex::new(Some(test_config("FyRun nested inner window", 320, 240))),
        result: Arc::clone(&result_slot),
    });
    let thread = WindowThread::spawn(config).expect("spawn outer nested-test window");
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut observed = None;
    while Instant::now() < deadline {
        let guard = result_slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(result) = guard.as_ref() {
            observed = Some(result.clone());
            break;
        }
        drop(guard);
        std::thread::sleep(Duration::from_millis(5));
    }
    let observed = observed.expect("nested run_display_window did not return");
    assert!(
        matches!(&observed, Err(VmmError::InvalidConfig(detail)) if detail.contains("nested run_display_window")),
        "expected nested-loop InvalidConfig, got {observed:?}"
    );
    assert!(find_window_handle("FyRun nested inner window").is_none());
    thread.stop();
    let outcome = join_bounded(thread, Duration::from_secs(2)).expect("outer window exits cleanly");
    assert_eq!(outcome, WindowOutcome::Stopped);
    assert!(find_window_handle(title).is_none());
}

#[test]
fn held_agent_cursor_lock_never_blocks_window_thread_or_drop() {
    let cursor = Arc::new(Mutex::new(AgentCursorState::default()));
    let ready = Arc::new(AtomicBool::new(false));
    let title = "FyRun cursor lock test";
    let mut config = test_config(title, 320, 240);
    config.agent_cursor = Arc::clone(&cursor);
    config.frame_source = Arc::new(ReadyFrameSource {
        ready: Arc::clone(&ready),
    });
    let thread = WindowThread::spawn(config).expect("spawn cursor-lock window");
    let raw = wait_for_window(title, Duration::from_secs(2)).expect("window became visible");
    let deadline = Instant::now() + Duration::from_secs(2);
    while !ready.load(Ordering::Acquire) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(ready.load(Ordering::Acquire), "window loop never ticked");

    // Phase 1: hold the cursor lock and send WM_KEYDOWN / WM_TIMER; none may block the UI thread.
    let guard = cursor
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // SAFETY: `raw` is live until `thread` is joined below.
    unsafe {
        SendMessageW(raw, WM_KEYDOWN, 0, (0x1C << 16) as isize);
    }
    assert!(
        guard.user_override_until.is_none(),
        "window thread mutated cursor state while the lock was held"
    );
    // SAFETY: `raw` is live; a refresh timer tick must not wait on the held cursor lock.
    unsafe {
        SendMessageW(raw, WM_TIMER, 1, 0);
    }
    drop(guard);
    // After release, the deferred user action is flushed on the next timer tick.
    // SAFETY: `raw` is live; the timer flush uses try_lock on the released cursor.
    unsafe {
        SendMessageW(raw, WM_TIMER, 1, 0);
    }
    let observed = cursor
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .user_override_until;
    assert!(
        observed.is_some(),
        "deferred user action was not flushed after lock release"
    );

    // Phase 2: hold the lock, send WM_KEYDOWN, then drop the WindowThread from a helper thread.
    let guard = cursor
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let raw_addr = raw as isize;
    let (tx, rx) = mpsc::channel();
    let helper = std::thread::spawn(move || {
        // SAFETY: `raw_addr` is live until this helper drops `thread` below.
        unsafe {
            SendMessageW(raw_addr as HWND, WM_KEYDOWN, 0, (0x1C << 16) as isize);
        }
        drop(thread);
        tx.send(()).expect("drop helper receiver alive");
    });
    let done = rx.recv_timeout(Duration::from_secs(2));
    drop(guard);
    helper.join().expect("join drop helper");
    assert!(
        done.is_ok(),
        "WindowThread::drop deadlocked on a held agent_cursor lock"
    );
    assert!(
        find_window_handle(title).is_none(),
        "HWND leaked after drop"
    );
}

struct PanicSink;

impl WindowInputSink for PanicSink {
    fn pointer(&self, _x: u32, _y: u32, _buttons: u8) {}
    fn scroll(&self, _delta: i32) {}
    fn key(&self, _evdev_code: u16, _pressed: bool) {
        panic!("input sink exploded");
    }
}

#[test]
fn input_worker_panic_stops_window_and_returns_err() {
    let title = "FyRun worker panic test";
    let mut config = test_config(title, 320, 240);
    config.input_sink = Arc::new(PanicSink);
    let thread = WindowThread::spawn(config).expect("spawn worker-panic window");
    let raw = wait_for_window(title, Duration::from_secs(2)).expect("window became visible");
    // SAFETY: `raw` is live until the window exits after the worker panic.
    let posted = unsafe { PostMessageW(raw, WM_KEYDOWN, 0, (0x1C << 16) as isize) };
    assert_ne!(posted, 0, "PostMessageW WM_KEYDOWN failed");
    let result = join_bounded(thread, Duration::from_secs(3));
    assert!(
        matches!(&result, Err(VmmError::Device(detail)) if detail.contains("input sink exploded")),
        "expected Device error containing worker panic detail, got {result:?}"
    );
    assert!(
        find_window_handle(title).is_none(),
        "HWND leaked after worker panic"
    );
}
