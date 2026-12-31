//! Cancellable RAII startup rendezvous and worker-exit stop guards for SMP vCPU workers.
use super::VcpuWake;
use crate::CpuState;
use crate::platform::Arm64Machine;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use vmm_contracts::VmmError;

impl super::Arm64SmpRunner<'_> {
    pub(super) fn finish_workers<T>(&self, workers: Result<T, VmmError>) -> Result<T, VmmError> {
        let monitor = self.machine.monitor();
        if let Err(cleanup) = monitor.clear_all() {
            monitor.clear_all_recover_poison();
            return Err(match workers {
                Err(worker) => VmmError::Device(format!("{worker}; monitor cleanup: {cleanup}")),
                Ok(_) => cleanup,
            });
        }
        workers
    }

    pub(super) fn secondary_cpu_state(
        &self,
        vcpu: u16,
        start: crate::platform::psci::SecondaryStart,
    ) -> CpuState {
        let cfg = self.machine.config();
        let ram_top = cfg.platform.ram_base.0.wrapping_add(cfg.platform.ram_size);
        let sp = ram_top.wrapping_sub(0x1000 + u64::from(vcpu) * 0x1_0000);
        let mut cpu = CpuState {
            pc: start.entry,
            sp_el1: sp,
            keys: start.keys,
            ..CpuState::default()
        };
        cpu.x[0] = start.context_id;
        cpu.sys.cntfrq_el0 = cfg.cntfrq_hz;
        cpu
    }
}

/// A native BSP spin loop can exhaust its budget while a newly started
/// secondary is still compiling its first blocks or servicing a timer WFI.
/// Give those workers one bounded scheduling opportunity at the first BSP
/// quantum boundary. Never charge guest steps or advance virtual time here.
#[derive(Default)]
pub(super) struct FirstSlice(AtomicU64);

impl FirstSlice {
    pub const GRACE: std::time::Duration = std::time::Duration::from_millis(10);

    pub fn progress(&self, machine: &Arm64Machine, id: u16) {
        self.0.fetch_or(1 << id, Ordering::Release);
        machine.wake().notify_all();
    }

    // An untimed WFI may need an SGI from a BSP waiting for this worker.
    // A timer WFI needs the wakeup batch before the BSP resumes polling.
    pub fn parked(&self, machine: &Arm64Machine, id: u16) -> Result<bool, VmmError> {
        let deadline = machine
            .timer()
            .next_future_deadline_tick_for_online(|v| Ok(v == id))?;
        if deadline.is_some() {
            return Ok(false);
        }
        self.progress(machine, id);
        Ok(true)
    }

    pub fn wait(&self, machine: &Arm64Machine) -> Result<(), VmmError> {
        let wake = machine.wake();
        let mut online = 0;
        for v in 1..machine.config().vcpu_count {
            if machine.psci().is_online(v)? {
                online |= 1 << v;
            }
        }
        if self.0.load(Ordering::Acquire) & online == online {
            return Ok(());
        }
        let deadline = std::time::Instant::now() + Self::GRACE;
        loop {
            let seq = wake.current_seq();
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero()
                || self.0.load(Ordering::Acquire) & online == online
                || wake.is_stopped()
                || machine.gate.paused()
            {
                return Ok(());
            }
            wake.wait_since(seq, remaining)?;
        }
    }
}

struct GateState {
    arrived: usize,
    total: usize,
    cancelled: bool,
}

/// Coordinates concurrent start of `total` vCPU executors without risking
/// deadlock if any worker fails initialization, fails to spawn, or panics before arriving.
pub(crate) struct StartupGate {
    state: Mutex<GateState>,
    cv: Condvar,
    wake: Arc<VcpuWake>,
}

pub(crate) struct StartupGuard<'a> {
    gate: &'a StartupGate,
    disarmed: bool,
}

/// RAII guard calling `wake.request_stop()` if a worker exits via `Err` or unwind panic.
pub(crate) struct WorkerStopGuard<'a> {
    wake: &'a VcpuWake,
    disarmed: bool,
}

impl<'a> WorkerStopGuard<'a> {
    pub(crate) fn new(wake: &'a VcpuWake) -> Self {
        Self {
            wake,
            disarmed: false,
        }
    }
    pub(crate) fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for WorkerStopGuard<'_> {
    fn drop(&mut self) {
        if !self.disarmed {
            self.wake.request_stop();
        }
    }
}

/// Parent-side RAII guard cancelling the gate and waking siblings on partial spawn failure/unwind.
pub(crate) struct SpawnLoopGuard<'a> {
    gate: Option<&'a StartupGate>,
    wake: &'a VcpuWake,
    armed: bool,
}

impl<'a> SpawnLoopGuard<'a> {
    pub(crate) fn new(gate: Option<&'a StartupGate>, wake: &'a VcpuWake) -> Self {
        Self {
            gate,
            wake,
            armed: true,
        }
    }
    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for SpawnLoopGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            if let Some(gate) = self.gate {
                gate.cancel();
            }
            self.wake.request_stop();
        }
    }
}

impl StartupGate {
    pub(crate) fn new(total: usize, wake: Arc<VcpuWake>) -> Self {
        Self {
            state: Mutex::new(GateState {
                arrived: 0,
                total,
                cancelled: false,
            }),
            cv: Condvar::new(),
            wake,
        }
    }

    pub(crate) fn guard(&self) -> StartupGuard<'_> {
        StartupGuard {
            gate: self,
            disarmed: false,
        }
    }

    pub(crate) fn cancel(&self) {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.cancelled = true;
        self.cv.notify_all();
        self.wake.request_stop();
    }

    /// Marks this worker as arrived and waits until all workers arrive or the gate is cancelled.
    /// Returns `true` when all workers arrived cleanly, `false` when cancelled.
    pub(crate) fn arrive_and_wait(&self, guard: &mut StartupGuard<'_>) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if st.cancelled {
            return false;
        }
        guard.disarmed = true;
        st.arrived += 1;
        if st.arrived >= st.total {
            self.cv.notify_all();
            return true;
        }
        while st.arrived < st.total && !st.cancelled {
            st = self.cv.wait(st).unwrap_or_else(|p| p.into_inner());
        }
        !st.cancelled
    }
}

impl Drop for StartupGuard<'_> {
    fn drop(&mut self) {
        if !self.disarmed {
            self.gate.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joined_monitor_panic_reports_both_errors_then_restarts() -> Result<(), VmmError> {
        use crate::smp::vcpu_exec::SpawnFault;
        use crate::{Arm64MachineConfig, Arm64SmpRunner, SmpEngineKind, platform::RAM_BASE};
        let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20).with_vcpus(2))?;
        let runner = Arm64SmpRunner::new(&m, SmpEngineKind::Interpreter);
        let monitor = m.monitor();
        monitor.record_with(1, RAM_BASE, 8, || Ok::<_, VmmError>(7))??;
        let active = monitor.active_flag();
        assert_eq!(active.load(Ordering::SeqCst), 1);
        let result = runner.run_with_initial_hook(
            vec![Some(m.initial_cpu_state()), None],
            10,
            Some(SpawnFault::PanicMonitor(1)),
        );
        let message = result.unwrap_err().to_string();
        assert!(message.contains("vCPU 1 worker panicked"), "{message}");
        assert!(
            message.contains("exclusive monitor lock poisoned"),
            "{message}"
        );
        assert_eq!(active.load(Ordering::SeqCst), 0);
        monitor.record_with(1, RAM_BASE, 8, || Ok::<_, VmmError>(9))??;
        assert_eq!(active.load(Ordering::SeqCst), 1);
        assert_eq!(runner.run(m.initial_cpu_state(), 1)?.vcpus.len(), 2);
        assert_eq!(active.load(Ordering::SeqCst), 0);
        Ok(())
    }

    #[test]
    fn startup_gate_cancels_waiters_on_drop_and_real_panic() {
        let wake = VcpuWake::shared();
        let gate = Arc::new(StartupGate::new(2, wake.clone()));
        let g1 = gate.clone();
        let waiter = std::thread::spawn(move || {
            let mut guard = g1.guard();
            g1.arrive_and_wait(&mut guard)
        });
        {
            let _failing = gate.guard();
        }
        assert!(matches!(waiter.join(), Ok(false)));
        assert!(wake.is_stopped());

        // Real unwinding panic inside a worker thread must cancel sibling waiters and stop wake.
        let wake2 = VcpuWake::shared();
        let gate2 = Arc::new(StartupGate::new(2, wake2.clone()));
        let g2 = gate2.clone();
        let waiter2 = std::thread::spawn(move || {
            let mut guard = g2.guard();
            g2.arrive_and_wait(&mut guard)
        });
        let g3 = gate2.clone();
        let panicker = std::thread::spawn(move || {
            let _guard = g3.guard();
            std::panic::resume_unwind(Box::new("simulated worker unwind"));
        });
        assert!(panicker.join().is_err());
        assert!(matches!(waiter2.join(), Ok(false)));
        assert!(wake2.is_stopped());
    }
}
