//! Unified cross-vCPU `TLBI *IS` / `IC` broadcast hub and condvar-based WFI/SGI wake hub.
use crate::{Arm64CpuProfile, Invalidate};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use vmm_contracts::VmmError;

const MAX_LOG: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoherenceEvent {
    Tlbi(Invalidate, u64),
    IcAll,
    IcPa(u64),
}

#[derive(Clone, Copy)]
struct LogEntry {
    epoch: u64,
    event: CoherenceEvent,
}

pub enum TlbiEvents {
    FlushAll,
    List(Vec<CoherenceEvent>),
}

#[derive(Default)]
struct EventLog {
    entries: VecDeque<LogEntry>,
    evicted_epoch: u64,
}

/// Lock-free atomic epoch paired with a bounded log for cross-vCPU `TLBI *IS` and `IC` replay.
pub struct TlbiBroadcast {
    epoch: Arc<AtomicU64>,
    ic_epoch: AtomicU64,
    log: Mutex<EventLog>,
    profile: std::sync::OnceLock<Arm64CpuProfile>,
}

impl Default for TlbiBroadcast {
    fn default() -> Self {
        Self::new()
    }
}

impl TlbiBroadcast {
    pub fn new() -> Self {
        Self {
            ic_epoch: AtomicU64::new(0),
            epoch: Arc::new(AtomicU64::new(0)),
            profile: std::sync::OnceLock::new(),
            log: Mutex::new(EventLog::default()),
        }
    }

    pub fn shared() -> Arc<Self> {
        Arc::new(Self::new())
    }

    /// Configure before constructing the first interpreter or JIT on this machine.
    pub fn set_cpu_profile(&self, profile: Arm64CpuProfile) -> Result<(), VmmError> {
        self.profile
            .set(profile)
            .map_err(|_| VmmError::InvalidConfig("machine CPU profile already selected".into()))
    }

    pub(crate) fn cpu_profile(&self) -> Arm64CpuProfile {
        *self.profile.get_or_init(Arm64CpuProfile::default)
    }

    /// Direct handle to the atomic coherence epoch polled inline by native JIT guards.
    pub fn epoch_flag(&self) -> Arc<AtomicU64> {
        self.epoch.clone()
    }

    #[inline]
    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    /// Counts IC publications even when the replay log has wrapped.
    pub fn ic_epoch(&self) -> u64 {
        self.ic_epoch.load(Ordering::SeqCst)
    }

    /// Advances the epoch without logging a TLB/IC event so native JIT guards exit
    /// lock-free SMP store mode on exclusive transitions with zero TLB/cache flushes.
    pub fn bump_epoch(&self) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
    }

    fn push(&self, event: CoherenceEvent) {
        let mut log = self.log.lock().unwrap_or_else(|poison| poison.into_inner());
        // Writers serialize here. Seeing the combined generation must imply
        // visibility of its IC generation and the preceding guest stores.
        if matches!(event, CoherenceEvent::IcAll | CoherenceEvent::IcPa(_)) {
            self.ic_epoch.fetch_add(1, Ordering::SeqCst);
        }
        let next = self.epoch.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
        if log.entries.len() >= MAX_LOG
            && let Some(evicted) = log.entries.pop_front()
        {
            log.evicted_epoch = evicted.epoch;
        }
        log.entries.push_back(LogEntry { epoch: next, event });
    }

    /// Publishes an inner-shareable TLB invalidation to every sibling vCPU.
    pub fn broadcast_tlbi(&self, kind: Invalidate, operand: u64) {
        self.push(CoherenceEvent::Tlbi(kind, operand));
    }

    /// Publishes an inner-shareable instruction-cache invalidation (`None` = `IC IALLUIS`).
    pub fn broadcast_ic(&self, pa: Option<u64>) {
        let event = match pa {
            Some(addr) => CoherenceEvent::IcPa(addr & !4095),
            None => CoherenceEvent::IcAll,
        };
        self.push(event);
    }

    /// Polls for broadcasts published after `*seen`. Returns `None` on the fast path.
    pub fn poll(&self, seen: &mut u64) -> Option<TlbiEvents> {
        self.poll_with_ic(seen).map(|(events, _)| events)
    }

    /// Atomically polls broadcasts after `*seen` along with the matching `ic_epoch`
    /// snapshot under the log lock so `ic_epoch` can never race ahead of `events`.
    pub fn poll_with_ic(&self, seen: &mut u64) -> Option<(TlbiEvents, u64)> {
        if self.epoch.load(Ordering::Acquire) == *seen {
            return None;
        }
        let log = self.log.lock().unwrap_or_else(|poison| poison.into_inner());
        let current = self.epoch.load(Ordering::Acquire);
        let ic_epoch = self.ic_epoch.load(Ordering::Acquire);
        if current == *seen {
            return None;
        }
        let prev = *seen;
        *seen = current;
        if prev < log.evicted_epoch {
            return Some((TlbiEvents::FlushAll, ic_epoch));
        }
        if log.entries.back().is_none_or(|e| e.epoch <= prev) {
            return Some((TlbiEvents::List(Vec::new()), ic_epoch));
        }
        let start = log.entries.partition_point(|e| e.epoch <= prev);
        let mut list = Vec::new();
        for entry in log.entries.range(start..) {
            if list.last() != Some(&entry.event) {
                list.push(entry.event);
            }
        }
        Some((TlbiEvents::List(list), ic_epoch))
    }
}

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
