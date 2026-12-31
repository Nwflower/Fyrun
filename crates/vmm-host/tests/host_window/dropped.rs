//! R2-B3 regression: real-window dropped input events are observable and notified.

#![cfg(windows)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use vmm_contracts::VmmError;
use vmm_host::window::{
    AgentCursorState, FrameSnapshot, WindowConfig, WindowFrameSource, WindowInputSink,
    WindowOutcome, WindowThread,
};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    FindWindowW, SendMessageW, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_MOUSEMOVE,
};

struct ReadyFrameSource {
    ready: Arc<AtomicBool>,
}

impl WindowFrameSource for ReadyFrameSource {
    fn latest_frame(&self) -> Option<FrameSnapshot> {
        self.ready.store(true, Ordering::Release);
        None
    }
}

struct SlowSink {
    entered: Arc<AtomicBool>,
    gate: Arc<(Mutex<bool>, Condvar)>,
    blocked_once: AtomicBool,
    dropped: Mutex<Vec<u64>>,
}

impl WindowInputSink for SlowSink {
    fn pointer(&self, _x: u32, _y: u32, _buttons: u8) {}
    fn scroll(&self, _delta: i32) {}
    fn key(&self, _evdev_code: u16, _pressed: bool) {
        self.entered.store(true, Ordering::Release);
        if !self.blocked_once.swap(true, Ordering::AcqRel) {
            let (lock, cv) = &*self.gate;
            let mut released = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            while !*released {
                released = cv
                    .wait(released)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        }
    }
    fn on_input_dropped(&self, total_dropped: u64) {
        self.dropped
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(total_dropped);
    }
}

fn test_config(title: &str, width: u32, height: u32) -> WindowConfig {
    WindowConfig {
        title: title.to_string(),
        initial_width: width,
        initial_height: height,
        frame_source: Arc::new(ReadyFrameSource {
            ready: Arc::new(AtomicBool::new(true)),
        }),
        input_sink: Arc::new(SlowSink {
            entered: Arc::new(AtomicBool::new(true)),
            gate: Arc::new((Mutex::new(true), Condvar::new())),
            blocked_once: AtomicBool::new(true),
            dropped: Mutex::new(Vec::new()),
        }),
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

fn wait_flag(flag: &AtomicBool, timeout: Duration, message: &str) {
    let deadline = Instant::now() + timeout;
    while !flag.load(Ordering::Acquire) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(flag.load(Ordering::Acquire), "{message}");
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

#[test]
fn real_window_dropped_input_events_are_observable_and_notified() {
    let entered = Arc::new(AtomicBool::new(false));
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let sink = Arc::new(SlowSink {
        entered: Arc::clone(&entered),
        gate: Arc::clone(&gate),
        blocked_once: AtomicBool::new(false),
        dropped: Mutex::new(Vec::new()),
    });
    let ready = Arc::new(AtomicBool::new(false));
    let title = "FyRun dropped input test";
    let mut config = test_config(title, 320, 240);
    config.input_sink = Arc::clone(&sink) as Arc<dyn WindowInputSink>;
    config.frame_source = Arc::new(ReadyFrameSource {
        ready: Arc::clone(&ready),
    });
    let thread = WindowThread::spawn(config).expect("spawn dropped-input window");
    let raw = wait_for_window(title, Duration::from_secs(2)).expect("window became visible");
    wait_flag(&ready, Duration::from_secs(2), "window loop never ticked");

    // First key enters the blocked sink; then flood >128 critical key events.
    // SAFETY: `raw` is live until `thread` is joined below.
    unsafe {
        SendMessageW(raw, WM_KEYDOWN, 0, (0x1C << 16) as isize);
    }
    wait_flag(
        &entered,
        Duration::from_secs(2),
        "slow sink never received the first key",
    );
    for _ in 0..200 {
        // SAFETY: `raw` is live; each WM_KEYDOWN enqueues one critical Key event.
        unsafe {
            SendMessageW(raw, WM_KEYDOWN, 0, (0x1C << 16) as isize);
        }
    }
    let dropped = thread.dropped_input_events();
    assert!(
        dropped > 0,
        "expected dropped input events to be observable, got {dropped}"
    );

    // Release the blocked sink; the worker must report the cumulative drop count.
    {
        let (lock, cv) = &*gate;
        *lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
        cv.notify_all();
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut notified = Vec::new();
    while Instant::now() < deadline {
        notified = sink
            .dropped
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if notified.iter().any(|&total| total > 0) {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        notified.iter().any(|&total| total > 0),
        "on_input_dropped was not notified: {notified:?}"
    );
    assert!(
        notified.iter().all(|&total| total <= dropped),
        "notification totals {notified:?} exceeded observed counter {dropped}"
    );

    thread.stop();
    let outcome = join_bounded(thread, Duration::from_secs(3)).expect("window exits cleanly");
    assert_eq!(outcome, WindowOutcome::Stopped);
    assert!(find_window_handle(title).is_none());
}

#[test]
fn full_critical_queue_ignores_pure_moves_but_counts_critical_events() {
    let entered = Arc::new(AtomicBool::new(false));
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let sink = Arc::new(SlowSink {
        entered: Arc::clone(&entered),
        gate: Arc::clone(&gate),
        blocked_once: AtomicBool::new(false),
        dropped: Mutex::new(Vec::new()),
    });
    let ready = Arc::new(AtomicBool::new(false));
    let title = "FyRun pure move overflow test";
    let mut config = test_config(title, 320, 240);
    config.input_sink = Arc::clone(&sink) as Arc<dyn WindowInputSink>;
    config.frame_source = Arc::new(ReadyFrameSource {
        ready: Arc::clone(&ready),
    });
    let thread = WindowThread::spawn(config).expect("spawn pure-move overflow window");
    let raw = wait_for_window(title, Duration::from_secs(2)).expect("window became visible");
    wait_flag(&ready, Duration::from_secs(2), "window loop never ticked");

    // Block the worker on the first key, leaving the queue empty.
    // SAFETY: `raw` is live until `thread` is joined below.
    unsafe {
        SendMessageW(raw, WM_KEYDOWN, 0, (0x1C << 16) as isize);
    }
    wait_flag(
        &entered,
        Duration::from_secs(2),
        "slow sink never received the first key",
    );

    // Fill the 128-entry queue with critical events: 127 keys + 1 mouse press.
    for _ in 0..127 {
        // SAFETY: `raw` is live; each WM_KEYDOWN enqueues one critical Key event.
        unsafe {
            SendMessageW(raw, WM_KEYDOWN, 0, (0x1C << 16) as isize);
        }
    }
    let click = (10 | (10 << 16)) as isize;
    // SAFETY: `raw` is live; WM_LBUTTONDOWN enqueues one critical Button event.
    unsafe {
        SendMessageW(raw, WM_LBUTTONDOWN, 1, click);
    }
    assert_eq!(thread.dropped_input_events(), 0);

    // Same-button drag move is a pure move: discarded without incrementing the counter.
    let drag = (20 | (20 << 16)) as isize;
    // SAFETY: `raw` is live; WM_MOUSEMOVE enqueues a pure Pointer move while buttons == 1.
    unsafe {
        SendMessageW(raw, WM_MOUSEMOVE, 1, drag);
    }
    assert_eq!(
        thread.dropped_input_events(),
        0,
        "pure move overflow must not increment dropped_input_events"
    );
    assert!(
        sink.dropped
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_empty(),
        "on_input_dropped must not fire for a discarded pure move"
    );

    // A critical event on the full critical queue is rejected and counted.
    // SAFETY: `raw` is live; WM_KEYUP enqueues one critical Key event.
    unsafe {
        SendMessageW(raw, WM_KEYUP, 0, (0x1C << 16) as isize);
    }
    assert_eq!(
        thread.dropped_input_events(),
        1,
        "critical overflow must increment dropped_input_events"
    );

    // Release the blocked sink; worker reports the single rejected critical event.
    {
        let (lock, cv) = &*gate;
        *lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
        cv.notify_all();
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut notified = Vec::new();
    while Instant::now() < deadline {
        notified = sink
            .dropped
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if !notified.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        notified,
        vec![1],
        "expected exactly one on_input_dropped(1)"
    );

    thread.stop();
    let outcome = join_bounded(thread, Duration::from_secs(3)).expect("window exits cleanly");
    assert_eq!(outcome, WindowOutcome::Stopped);
    assert!(find_window_handle(title).is_none());
}
