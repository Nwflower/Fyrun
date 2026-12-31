//! Bound one stuck WHP entry without creating a thread per translated span.
use fyrun_hypervisor::VcpuCanceller;
use fyrun_types::VmmError;
use std::io::Write;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
    mpsc,
};
use std::time::Duration;

#[derive(Default)]
struct Progress {
    last: u64,
    reported: bool,
}
impl Progress {
    // Retry a stalled entry even after an accepted cancellation. Completion
    // can race the request. Report at most one error per stalled sequence.
    fn tick(&mut self, current: u64, cancel: &dyn VcpuCanceller) -> Option<VmmError> {
        if current != self.last {
            self.last = current;
            self.reported = false;
        } else if current & 1 != 0
            && let Err(e) = cancel.cancel()
            && !self.reported
        {
            self.reported = true;
            return Some(e);
        }
        None
    }
}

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
                let mut progress = Progress::default();
                while rx.recv_timeout(Duration::from_secs(2))
                    == Err(mpsc::RecvTimeoutError::Timeout)
                {
                    let current = observed.load(Ordering::Acquire);
                    if let Some(e) = progress.tick(current, cancel.as_ref()) {
                        // A closed diagnostic stream must not stop cancellation retries.
                        let _ = writeln!(
                            std::io::stderr(),
                            "ARM64 WHP watchdog cancel failed (entry {current}), retrying: {e}"
                        );
                    }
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
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            let _ = writeln!(std::io::stderr(), "ARM64 WHP watchdog thread panicked");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Mock(AtomicU64);
    impl VcpuCanceller for Mock {
        fn vcpu_id(&self) -> u32 {
            0
        }
        fn cancel(&self) -> Result<(), VmmError> {
            if self.0.fetch_add(1, Ordering::Relaxed) == 2 {
                Ok(())
            } else {
                Err(VmmError::Device("mock cancel".into()))
            }
        }
    }
    #[test]
    fn retries_even_after_acceptance_and_reports_once_per_stall() {
        let mock = Mock(AtomicU64::new(0));
        let mut progress = Progress::default();
        for (seq, reported) in [
            (0, false),
            (1, false),
            (1, true),
            (1, false),
            (1, false),
            (2, false),
            (2, false),
            (3, false),
            (3, true),
        ] {
            assert_eq!(progress.tick(seq, &mock).is_some(), reported);
        }
        assert_eq!(mock.0.load(Ordering::Relaxed), 4);
    }
}
