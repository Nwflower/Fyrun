//! Wait and wake lifecycle for machine-owned worker threads.
use fyrun_types::VmmError;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// Condvar-backed wake hub for cross-vCPU `PSCI CPU_ON`, `ICC_SGI1R_EL1`, timers, and shutdown.
pub struct VcpuWake {
    seq: Mutex<u64>,
    cv: Condvar,
    stop: AtomicBool,
}

impl Default for VcpuWake {
    fn default() -> Self {
        Self::new()
    }
}

impl VcpuWake {
    pub fn new() -> Self {
        Self {
            seq: Mutex::new(0),
            cv: Condvar::new(),
            stop: AtomicBool::new(false),
        }
    }

    pub fn shared() -> Arc<Self> {
        Arc::new(Self::new())
    }

    pub fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.notify_all();
    }

    pub fn clear_stop(&self) {
        self.stop.store(false, Ordering::Release);
    }

    pub fn current_seq(&self) -> u64 {
        self.seq.lock().map(|g| *g).unwrap_or(0)
    }

    pub fn notify_all(&self) {
        let mut guard = self.seq.lock().unwrap_or_else(|poison| poison.into_inner());
        *guard = guard.wrapping_add(1);
        self.cv.notify_all();
    }

    /// Waits until `seq` advances, `stop` is set, or `timeout` elapses.
    /// Returns an explicit `VmmError` if the wake mutex was poisoned.
    pub fn wait_since(&self, seen_seq: u64, timeout: Duration) -> Result<(), VmmError> {
        let guard = self
            .seq
            .lock()
            .map_err(|_| VmmError::Device("vCPU wake lock poisoned".into()))?;
        if *guard != seen_seq || self.is_stopped() {
            return Ok(());
        }
        let (_guard, _timeout) = self
            .cv
            .wait_timeout(guard, timeout)
            .map_err(|_| VmmError::Device("vCPU wake condvar poisoned".into()))?;
        Ok(())
    }
}
