// SPDX-License-Identifier: GPL-3.0-only
// FyRun Rootstock Monitor host wiring (adapted from local lab commit
// be8b8eec21cbe3b808b4ed57fe3445874d5d7dcc; lab prototype referenced
// qemu-reims-vgpu accel/rootstock commit c1e550be190bddbf69fcaed5217f54ed2223f513,
// original SPDX: GPL-2.0-or-later; no QEMU source copied).

//! OS-agnostic vCPU entry/inhibition gate with timeout and permanent halt on cancel failure.

use fyrun_types::VmmError;
use std::sync::atomic::{AtomicBool, Ordering::*};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

const INHIBIT_TIMEOUT: Duration = Duration::from_secs(5);
const CANCEL_RETRY_INTERVAL: Duration = Duration::from_millis(1);

#[derive(Default)]
struct State {
    inhibitors: u32,
    in_whp: u64,
}

pub(crate) struct InhibitGuard<'a>(&'a InhibitGate);

impl Drop for InhibitGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        st.inhibitors = st.inhibitors.saturating_sub(1);
        if st.inhibitors == 0 {
            self.0.cv.notify_all();
        }
    }
}

/// Coordinates vCPU hypervisor entry with exclusive memory-mapping updates.
/// Any cancellation failure, inhibition timeout, or aborted transaction permanently halts entry.
pub(crate) struct InhibitGate {
    cpus: u32,
    state: Mutex<State>,
    cv: Condvar,
    failure: OnceLock<String>,
}

impl InhibitGate {
    pub(crate) fn new(cpus: u32) -> Self {
        Self {
            cpus,
            state: Mutex::new(State::default()),
            cv: Condvar::new(),
            failure: OnceLock::new(),
        }
    }

    pub(crate) fn fail(&self, reason: impl Into<String>) {
        let _guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let _ = self.failure.set(reason.into());
        self.cv.notify_all();
    }

    pub(crate) fn failure(&self) -> Option<&str> {
        self.failure.get().map(String::as_str)
    }

    pub(crate) fn wake_all(&self) {
        let _guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        self.cv.notify_all();
    }

    /// Blocks until no update inhibits entry, then marks `index` as active in the hypervisor.
    pub(crate) fn enter(&self, index: u32, stop: &AtomicBool) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        while st.inhibitors > 0 && !stop.load(Acquire) && self.failure.get().is_none() {
            st = self.cv.wait(st).unwrap_or_else(|p| p.into_inner());
        }
        if stop.load(Acquire) || self.failure.get().is_some() {
            return false;
        }
        st.in_whp |= 1u64 << index;
        true
    }

    /// Clears `index`'s active bit and wakes waiting inhibitors once all vCPUs have exited.
    pub(crate) fn leave(&self, index: u32) {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.in_whp &= !(1u64 << index);
        if st.in_whp == 0 && st.inhibitors > 0 {
            self.cv.notify_all();
        }
    }

    /// Cancels all vCPUs currently marked active; records the first failure and keeps canceling others.
    pub(crate) fn cancel_active(
        &self,
        mut cancel: impl FnMut(u32) -> Result<(), VmmError>,
    ) -> Result<(), VmmError> {
        let mask = self.state.lock().unwrap_or_else(|p| p.into_inner()).in_whp;
        let mut first_err = None;
        for cpu in 0..self.cpus {
            if mask & (1u64 << cpu) != 0
                && let Err(e) = cancel(cpu)
            {
                self.fail(format!("cancel vCPU {cpu} failed: {e}"));
                first_err.get_or_insert(e);
            }
        }
        first_err.map_or(Ok(()), Err)
    }

    pub(crate) fn inhibit(
        &self,
        cancel: impl FnMut(u32) -> Result<(), VmmError>,
    ) -> Result<InhibitGuard<'_>, VmmError> {
        self.inhibit_with_timeout(INHIBIT_TIMEOUT, cancel)
    }

    fn acquire_guard(&self) -> Result<InhibitGuard<'_>, VmmError> {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(err) = self.failure.get() {
            return Err(VmmError::MemoryMap(err.clone()));
        }
        st.inhibitors += 1;
        Ok(InhibitGuard(self))
    }

    pub(crate) fn inhibit_with_timeout(
        &self,
        timeout: Duration,
        mut cancel: impl FnMut(u32) -> Result<(), VmmError>,
    ) -> Result<InhibitGuard<'_>, VmmError> {
        let begin = Instant::now();
        // Acquire `guard` before holding `st` so `st` always drops before `InhibitGuard::drop`.
        let guard = self.acquire_guard()?;
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        while st.in_whp != 0 {
            if let Some(err) = self.failure.get() {
                return Err(VmmError::MemoryMap(err.clone()));
            }
            if begin.elapsed() >= timeout {
                let err = format!("inhibit timeout, active vCPUs {:#x}", st.in_whp);
                let _ = self.failure.set(err.clone());
                self.cv.notify_all();
                return Err(VmmError::MemoryMap(err));
            }
            let mask = st.in_whp;
            drop(st);
            let mut cancel_err = None;
            for cpu in 0..self.cpus {
                if mask & (1u64 << cpu) != 0
                    && let Err(e) = cancel(cpu)
                {
                    let msg = format!("cancel vCPU {cpu} failed during inhibit: {e}");
                    self.fail(msg.clone());
                    cancel_err.get_or_insert(msg);
                }
            }
            if let Some(msg) = cancel_err {
                return Err(VmmError::MemoryMap(msg));
            }
            st = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if st.in_whp != 0 {
                let (next, _) = self
                    .cv
                    .wait_timeout(st, CANCEL_RETRY_INTERVAL)
                    .unwrap_or_else(|p| p.into_inner());
                st = next;
            }
        }
        drop(st);
        Ok(guard)
    }

    #[cfg(test)]
    pub(crate) fn inhibitor_count(&self) -> u32 {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .inhibitors
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn inhibit_cancels_active_vcpu_and_blocks_reentry_until_drop() {
        let gate = Arc::new(InhibitGate::new(2));
        let stop = AtomicBool::new(false);
        assert!(gate.enter(0, &stop));
        let cancels = Arc::new(AtomicUsize::new(0));
        let gate_bg = Arc::clone(&gate);
        let cancels_bg = Arc::clone(&cancels);
        let guard = gate
            .inhibit_with_timeout(Duration::from_secs(1), move |cpu| {
                assert_eq!(cpu, 0);
                cancels_bg.fetch_add(1, Relaxed);
                gate_bg.leave(0);
                Ok(())
            })
            .unwrap();
        assert_eq!(cancels.load(Relaxed), 1);
        assert_eq!(gate.inhibitor_count(), 1);
        drop(guard);
        assert_eq!(gate.inhibitor_count(), 0);
        assert!(gate.enter(0, &stop));
        gate.leave(0);
    }

    #[test]
    fn inhibit_timeout_permanently_halts_reentry() {
        let gate = InhibitGate::new(1);
        let stop = AtomicBool::new(false);
        assert!(gate.enter(0, &stop));
        let err = gate
            .inhibit_with_timeout(Duration::from_millis(10), |_| Ok(()))
            .err()
            .expect("must time out");
        assert!(err.to_string().contains("inhibit timeout"), "{err}");
        assert!(gate.failure().is_some());
        gate.leave(0);
        assert!(!gate.enter(0, &stop));
        assert!(gate.inhibit(|_| Ok(())).is_err());
    }

    #[test]
    fn cancel_failure_permanently_halts_reentry() {
        let gate = InhibitGate::new(2);
        let stop = AtomicBool::new(false);
        assert!(gate.enter(1, &stop));
        let err = gate
            .inhibit_with_timeout(Duration::from_secs(1), |cpu| {
                Err(VmmError::HypervisorOp {
                    op: "WHvCancelRunVirtualProcessor",
                    detail: format!("injected failure on vCPU {cpu}"),
                })
            })
            .err()
            .expect("cancel error must fail inhibit");
        assert!(err.to_string().contains("cancel vCPU 1 failed"), "{err}");
        assert!(gate.failure().is_some());
        gate.leave(1);
        assert!(!gate.enter(0, &stop));
        assert!(!gate.enter(1, &stop));
        assert!(gate.inhibit(|_| Ok(())).is_err());
    }

    #[test]
    fn cancel_active_halts_on_error_and_continues_canceling_other_vcpus() {
        let gate = InhibitGate::new(3);
        let stop = AtomicBool::new(false);
        assert!(gate.enter(0, &stop));
        assert!(gate.enter(2, &stop));
        let mut attempted = Vec::new();
        let err = gate
            .cancel_active(|cpu| {
                attempted.push(cpu);
                if cpu == 0 {
                    Err(VmmError::HypervisorOp {
                        op: "WHvCancelRunVirtualProcessor",
                        detail: "injected".into(),
                    })
                } else {
                    Ok(())
                }
            })
            .unwrap_err();
        assert_eq!(attempted, vec![0, 2]);
        assert!(err.to_string().contains("injected"), "{err}");
        assert!(gate.failure().is_some());
        gate.leave(0);
        gate.leave(2);
        gate.wake_all();
        assert!(!gate.enter(0, &stop));
    }
}
