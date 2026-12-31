//! Asynchronous input worker thread and RAII teardown guard.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use super::super::WindowInputSink;
use super::super::input::{AsyncInputQueue, UiInputEvent};
use super::state::WindowShared;

/// Owns the input worker thread; dropping it closes the queue and joins the worker.
pub(super) struct InputWorkerGuard {
    queue: Arc<AsyncInputQueue>,
    handle: Option<JoinHandle<()>>,
    shared: Arc<WindowShared>,
}

impl InputWorkerGuard {
    pub(super) fn spawn(
        queue: Arc<AsyncInputQueue>,
        sink: Arc<dyn WindowInputSink>,
        shared: Arc<WindowShared>,
    ) -> std::io::Result<Self> {
        let worker_queue = Arc::clone(&queue);
        let worker_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("reims-window-input".into())
            .spawn(move || run_worker(worker_queue, sink, worker_shared))?;
        Ok(Self {
            queue,
            handle: Some(handle),
            shared,
        })
    }
}

fn run_worker(
    queue: Arc<AsyncInputQueue>,
    sink: Arc<dyn WindowInputSink>,
    shared: Arc<WindowShared>,
) {
    let result = catch_unwind(AssertUnwindSafe(|| drain_input(queue, sink)));
    if let Err(payload) = result {
        shared.record_panic("window input sink panicked", payload);
        super::post_wakeup(&shared.hwnd_slot, super::WM_APP_STOP);
    }
}

fn drain_input(queue: Arc<AsyncInputQueue>, sink: Arc<dyn WindowInputSink>) {
    let mut reported_dropped = 0u64;
    while let Some(event) = queue.pop_blocking() {
        let dropped = queue.dropped_events();
        if dropped > reported_dropped {
            reported_dropped = dropped;
            sink.on_input_dropped(dropped);
        }
        match event {
            UiInputEvent::Pointer { x, y, buttons } | UiInputEvent::Button { x, y, buttons } => {
                sink.pointer(x, y, buttons);
            }
            UiInputEvent::Scroll(delta) => sink.scroll(delta),
            UiInputEvent::Key { code, pressed } => sink.key(code, pressed),
        }
    }
    let dropped = queue.dropped_events();
    if dropped > reported_dropped {
        sink.on_input_dropped(dropped);
    }
}

impl Drop for InputWorkerGuard {
    fn drop(&mut self) {
        self.queue.reset_keys();
        self.queue.close();
        if let Some(handle) = self.handle.take()
            && handle.join().is_err()
        {
            self.shared
                .record_fatal("window input worker panicked".to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct RecordingSink {
        dropped: Mutex<Vec<u64>>,
    }

    impl WindowInputSink for RecordingSink {
        fn pointer(&self, _x: u32, _y: u32, _buttons: u8) {}
        fn scroll(&self, _delta: i32) {}
        fn key(&self, _evdev_code: u16, _pressed: bool) {}
        fn on_input_dropped(&self, total_dropped: u64) {
            self.dropped
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(total_dropped);
        }
    }

    #[test]
    fn preexisting_dropped_count_is_reported_when_worker_starts() {
        let queue = Arc::new(AsyncInputQueue::new());
        for i in 0..129i32 {
            queue.push(UiInputEvent::Scroll(i));
        }
        assert_eq!(queue.dropped_events(), 1);
        let sink = Arc::new(RecordingSink {
            dropped: Mutex::new(Vec::new()),
        });
        let worker_queue = Arc::clone(&queue);
        let worker_sink: Arc<dyn WindowInputSink> = sink.clone();
        let handle = thread::spawn(move || drain_input(worker_queue, worker_sink));
        queue.close();
        assert!(handle.join().is_ok(), "worker joins cleanly");
        let reported = sink
            .dropped
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        assert_eq!(reported, vec![1]);
    }
}
