//! Cooperative pause at engine boundaries. Even a powered-down secondary
//! participates so PSCI cannot consume a pending CPU_ON during serialization.
use crate::{CpuState, platform::Arm64Machine};
use fyrun_types::VmmError;
use std::sync::{
    Arc, Condvar, Mutex, MutexGuard,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, VmmError>;

pub(crate) struct PauseGate {
    pub(crate) management: Mutex<()>,
    frozen: AtomicBool,
    requested: AtomicBool,
    slots: Mutex<Vec<Option<CpuState>>>,
    changed: Condvar,
    pub exits: AtomicU64,
    running: AtomicBool,
    completed: AtomicBool,
}

pub(super) struct Session<'a>(&'a Arm64Machine);

/// Owned pause and exit-counter lifecycle for an external vCPU runner.
pub struct ExternalRunSession {
    machine: Arc<Arm64Machine>,
}

/// Cloneable worker handle derived from [`ExternalRunSession`] for owned vCPU threads.
#[derive(Clone)]
pub struct ExternalRunHandle {
    machine: Arc<Arm64Machine>,
}

impl ExternalRunSession {
    pub fn handle(&self) -> ExternalRunHandle {
        ExternalRunHandle {
            machine: Arc::clone(&self.machine),
        }
    }

    pub fn is_pause_requested(&self) -> bool {
        self.machine.gate.paused()
    }

    pub fn is_frozen(&self) -> bool {
        self.machine.gate.frozen()
    }

    pub fn add_exits(&self, delta: u64) {
        self.machine.gate.exits.fetch_add(delta, Ordering::Relaxed);
    }

    pub fn checkpoint(&self, vcpu: u16) -> Result<()> {
        self.machine
            .gate
            .checkpoint(&self.machine, vcpu, CpuState::default)
    }

    pub fn mark_finished(&self, vcpu: u16) -> Result<()> {
        self.machine.gate.finished(vcpu, &CpuState::default())
    }
}

impl ExternalRunHandle {
    pub fn is_pause_requested(&self) -> bool {
        self.machine.gate.paused()
    }

    pub fn add_exits(&self, delta: u64) {
        self.machine.gate.exits.fetch_add(delta, Ordering::Relaxed);
    }

    pub fn checkpoint(&self, vcpu: u16) -> Result<()> {
        self.machine
            .gate
            .checkpoint(&self.machine, vcpu, CpuState::default)
    }

    pub fn mark_finished(&self, vcpu: u16) -> Result<()> {
        self.machine.gate.finished(vcpu, &CpuState::default())
    }
}

fn end_session(machine: &Arm64Machine) {
    let gate = &machine.gate;
    machine.wake().request_stop();
    machine.freeze_usb_clock();
    gate.requested.store(false, Ordering::Release);
    gate.frozen.store(false, Ordering::Release);
    gate.changed.notify_all();
    if let Err(e) = machine.timer().set_realtime(false) {
        eprintln!("ARM64 clock stop failed: {e}");
    }
    gate.completed.store(true, Ordering::Release);
    gate.running.store(false, Ordering::Release);
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        end_session(self.0);
    }
}

impl Drop for ExternalRunSession {
    fn drop(&mut self) {
        end_session(&self.machine);
    }
}

impl PauseGate {
    pub(crate) fn new(count: u16) -> Self {
        Self {
            management: Mutex::new(()),
            frozen: AtomicBool::new(false),
            requested: AtomicBool::new(false),
            slots: Mutex::new(vec![None; usize::from(count)]),
            changed: Condvar::new(),
            exits: AtomicU64::new(0),
            running: AtomicBool::new(false),
            completed: AtomicBool::new(false),
        }
    }

    fn lock(&self) -> Result<MutexGuard<'_, Vec<Option<CpuState>>>> {
        self.slots
            .lock()
            .map_err(|_| VmmError::Device("pause gate poisoned".into()))
    }

    fn start_session(&self, machine: &Arm64Machine, realtime: bool) -> Result<()> {
        let mut slots = self.lock()?;
        if self.running.swap(true, Ordering::AcqRel) {
            return Err(VmmError::Device("ARM64 runner already active".into()));
        }
        // Preserve an early shutdown arriving immediately after control ready.
        if self.completed.swap(false, Ordering::AcqRel) {
            machine.wake().clear_stop();
        }
        slots.fill(None);
        self.exits.store(0, Ordering::Relaxed);
        machine.freeze_usb_clock();
        if let Err(e) = machine.timer().set_realtime(realtime) {
            self.running.store(false, Ordering::Release);
            return Err(e);
        }
        Ok(())
    }

    pub(super) fn begin<'a>(
        &self,
        machine: &'a Arm64Machine,
        realtime: bool,
    ) -> Result<Session<'a>> {
        self.start_session(machine, realtime)?;
        Ok(Session(machine))
    }

    pub(super) fn checkpoint(
        &self,
        machine: &Arm64Machine,
        id: u16,
        capture: impl FnOnce() -> CpuState,
    ) -> Result<()> {
        if !self.requested.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut slots = self.lock()?;
        let index = usize::from(id);
        let slot = slots
            .get_mut(index)
            .ok_or_else(|| VmmError::InvalidConfig(format!("invalid vCPU index {id}")))?;
        *slot = Some(capture());
        self.changed.notify_all();
        while self.requested.load(Ordering::Acquire) && !machine.wake().is_stopped() {
            let seq = machine.wake().current_seq();
            drop(slots);
            machine.wake().wait_since(seq, Duration::from_secs(60))?;
            slots = self.lock()?;
        }
        if let Some(slot) = slots.get_mut(index) {
            *slot = None;
        }
        Ok(())
    }

    pub(super) fn finished(&self, id: u16, cpu: &CpuState) -> Result<()> {
        let mut slots = self.lock()?;
        let slot = slots
            .get_mut(usize::from(id))
            .ok_or_else(|| VmmError::InvalidConfig(format!("invalid vCPU index {id}")))?;
        *slot = Some(cpu.clone());
        self.changed.notify_all();
        Ok(())
    }

    pub(crate) fn begin_external(
        &self,
        machine: Arc<Arm64Machine>,
        realtime: bool,
    ) -> Result<ExternalRunSession> {
        self.start_session(&machine, realtime)?;
        Ok(ExternalRunSession { machine })
    }

    pub(crate) fn frozen(&self) -> bool {
        self.frozen.load(Ordering::Acquire)
    }

    pub(crate) fn paused(&self) -> bool {
        self.requested.load(Ordering::Acquire)
    }

    pub(crate) fn vcpus_active(&self) -> bool {
        self.running.load(Ordering::Acquire) && !self.frozen()
    }

    pub(crate) fn pause(&self, machine: &Arm64Machine) -> Result<()> {
        let mut slots = self.lock()?;
        if self.requested.swap(true, Ordering::AcqRel) {
            return Err(VmmError::Device("already paused".into()));
        }
        machine.wake().notify_all();
        let start = Instant::now();
        let result = (|| {
            loop {
                if machine.wake().is_stopped() || start.elapsed() >= Duration::from_secs(10) {
                    return Err(VmmError::Device("vCPUs stopped or pause timed out".into()));
                }
                if self.running.load(Ordering::Acquire) && slots.iter().all(Option::is_some) {
                    machine.timer().freeze()?;
                    machine.freeze_usb_clock();
                    self.frozen.store(true, Ordering::Release);
                    return Ok(());
                }
                slots = self
                    .changed
                    .wait_timeout(slots, Duration::from_millis(50))
                    .map_err(|_| VmmError::Device("pause wait poisoned".into()))?
                    .0;
            }
        })();
        if result.is_err() {
            self.requested.store(false, Ordering::Release);
            machine.wake().notify_all();
        }
        result
    }

    pub(crate) fn snapshot(&self) -> Result<Vec<CpuState>> {
        let slots = self.lock()?;
        if !self.frozen() {
            return Err(VmmError::VmState("pause before snapshot".into()));
        }
        slots
            .iter()
            .cloned()
            .collect::<Option<_>>()
            .ok_or_else(|| VmmError::VmState("vCPUs not parked".into()))
    }

    pub(crate) fn resume(&self, machine: &Arm64Machine) -> Result<()> {
        let _slots = self.lock()?;
        if !self.paused() {
            return Err(VmmError::Device("already running".into()));
        }
        machine.timer().thaw()?;
        machine.freeze_usb_clock();
        self.frozen.store(false, Ordering::Release);
        self.requested.store(false, Ordering::Release);
        machine.wake().notify_all();
        Ok(())
    }
}
