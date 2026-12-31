//! Bound one stuck WHP entry without creating a thread per translated span.
use fyrun_hypervisor::VcpuCanceller;
use fyrun_types::VmmError;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
    mpsc,
};
use std::time::Duration;

pub(super) struct Watch {
    sequence: Arc<AtomicU64>,
    stop: mpsc::Sender<()>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl Watch {
    pub fn new(cancel: Arc<dyn VcpuCanceller>) -> Result<Self, VmmError> {
        let sequence = Arc::new(AtomicU64::new(0));
        let observed = sequence.clone();
        let (stop, rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("arm64-whp-watch".into())
            .spawn(move || {
                let mut last = 0;
                while rx.recv_timeout(Duration::from_secs(2))
                    == Err(mpsc::RecvTimeoutError::Timeout)
                {
                    let current = observed.load(Ordering::Acquire);
                    if current & 1 != 0 && current == last {
                        // Cancellation can race a completed entry. Keep watching
                        // until teardown even if the backend accepts the request.
                        let _ = cancel.cancel();
                    }
                    last = current;
                }
            })
            .map_err(|e| VmmError::Device(format!("WHP watchdog: {e}")))?;
        Ok(Self {
            sequence,
            stop,
            thread: Some(thread),
        })
    }
    pub fn enter(&self) {
        self.sequence.fetch_add(1, Ordering::Release);
    }
    pub fn leave(&self) {
        self.sequence.fetch_add(1, Ordering::Release);
    }
}
impl Drop for Watch {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
