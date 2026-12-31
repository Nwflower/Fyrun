//! Concurrent multi-vCPU ARM64 SMP runner with persistent PSCI lifecycle and virtual time.
use super::startup::{SpawnLoopGuard, StartupGate, WorkerStopGuard};
#[cfg(test)]
use super::vcpu_exec::SpawnFault;
use super::vcpu_exec::{SmpEngineKind, SmpRunOutcome, VcpuExec, VcpuExit};
use crate::platform::Arm64Machine;
use crate::{CpuState, ExitReason};
use fyrun_types::VmmError;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

const WAIT_SLICE: Duration = Duration::from_millis(2);
pub const DEFAULT_SLICE_BUDGET: u64 = 262_144;

pub(super) struct SmpSync<'a> {
    pub(super) first_dispatch: Option<&'a super::startup::FirstSlice>,
    pub(super) first_slice: &'a super::startup::FirstSlice,
    pub(super) wfi_mask: &'a AtomicU64,
    pub(super) exited_mask: &'a AtomicU64,
    pub(super) wfi_jump_lock: &'a Mutex<()>,
    start_gate: Option<std::sync::Arc<StartupGate>>,
}

/// Concurrent multi-vCPU execution orchestrator over a shared `Arm64Machine`.
pub struct Arm64SmpRunner<'a> {
    pub(super) machine: &'a Arm64Machine,
    pub(super) realtime: bool,
    el0_trace: Option<std::sync::Arc<crate::El0Trace>>,
    slice_budget: u64,
    kind: SmpEngineKind,
    telemetry: Option<std::sync::Arc<super::LiveTelemetry>>,
    emit_stats: bool,
    exit_profiling: bool,
    #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
    shared_code_cache: Option<std::sync::Arc<fyrun_jit::SharedCodeCache>>,
}

impl SmpEngineKind {
    pub fn validate(self, machine: &Arm64Machine) -> Result<(), VmmError> {
        if self == Self::Whp {
            if machine.config().vcpu_count != 1
                || machine.config().profile != crate::platform::Arm64MachineProfile::LinuxVirt
            {
                return Err(VmmError::Unsupported(
                    "ARM64 WHP requires linux-virt with one vCPU",
                ));
            }
            if !cfg!(all(windows, target_arch = "x86_64")) {
                return Err(VmmError::Unsupported("ARM64 WHP requires Windows x86-64"));
            }
        }
        Ok(())
    }

    /// Preserve the AVX2-host fallback. VcpuExec also caps native engines
    /// on hosts where AVX2 is absent but SSSE3 or SSE4 may be present.
    pub fn for_machine(self, machine: &Arm64Machine) -> Self {
        #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
        if self == Self::Jit
            && machine.host_simd_cap() == fyrun_types::HostSimdCap::Sse2
            && is_x86_feature_detected!("avx2")
        {
            return Self::Interpreter;
        }
        self
    }
}

impl<'a> Arm64SmpRunner<'a> {
    pub fn new(machine: &'a Arm64Machine, kind: SmpEngineKind) -> Self {
        machine.gic().attach_wake(machine.wake());
        Self {
            machine,
            kind,
            realtime: false,
            telemetry: None,
            emit_stats: false,
            exit_profiling: false,
            #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
            shared_code_cache: None,
            el0_trace: None,
            slice_budget: DEFAULT_SLICE_BUDGET,
        }
    }

    pub fn with_el0_trace(mut self, trace: Option<std::sync::Arc<crate::El0Trace>>) -> Self {
        self.el0_trace = trace;
        self
    }

    pub fn with_telemetry(
        mut self,
        telemetry: Option<std::sync::Arc<super::LiveTelemetry>>,
    ) -> Self {
        self.telemetry = telemetry;
        self
    }

    pub fn with_jit_stats(mut self, enabled: bool) -> Self {
        self.emit_stats = enabled;
        self
    }

    /// Collect per-worker slow JIT exits and time spent waiting in WFI.
    pub fn with_exit_profiling(mut self, enabled: bool) -> Self {
        self.exit_profiling = enabled;
        self
    }

    /// Opt into one JIT arena across workers. Reserve it for this machine only.
    /// Each run starts cold, including after a snapshot restore or RAM edits.
    #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
    pub fn with_shared_code_cache(
        mut self,
        shared: std::sync::Arc<fyrun_jit::SharedCodeCache>,
    ) -> Self {
        if self.kind == SmpEngineKind::Jit {
            self.shared_code_cache = Some(shared);
        }
        self
    }

    pub fn with_slice_budget(mut self, steps: u64) -> Self {
        self.slice_budget = steps.max(1);
        self
    }
    pub fn with_realtime(mut self, enabled: bool) -> Self {
        self.realtime = enabled;
        self
    }

    fn management(&self) -> Result<std::sync::MutexGuard<'_, ()>, VmmError> {
        self.machine
            .gate
            .management
            .lock()
            .map_err(|_| VmmError::Device("control lock poisoned".into()))
    }

    pub fn pause(&self) -> Result<(), VmmError> {
        let _guard = self.management()?;
        self.machine.gate.pause(self.machine)
    }

    pub fn resume(&self) -> Result<(), VmmError> {
        let _guard = self.management()?;
        self.machine.gate.resume(self.machine)
    }

    fn run_active_slice(
        &self,
        vcpu: u16,
        exec: &mut VcpuExec,
        remaining: &mut u64,
        total_retired: &mut u64,
        sync: &SmpSync<'_>,
    ) -> Result<ExitReason, VmmError> {
        let wake = self.machine.wake();
        let gic = exec.platform().gic().clone();
        let first = !self.realtime && *total_retired == 0 && self.machine.config().vcpu_count > 1;
        let mut progress = (first && vcpu != 0).then_some((sync, vcpu));
        let mut first_bsp = first && vcpu == 0;
        let time_wfi = self.exit_profiling || self.telemetry.is_some();
        while *remaining != 0 {
            if wake.is_stopped() {
                return Ok(ExitReason::SystemOff);
            }
            self.machine
                .gate
                .checkpoint(self.machine, vcpu, || exec.state())?;
            if wake.is_stopped() {
                return Ok(ExitReason::SystemOff);
            }
            self.service_host(vcpu)?;
            // Preserve a second dispatch even for budgets shorter than one quantum.
            let slice = if first_bsp {
                remaining.div_ceil(2).min(self.slice_budget)
            } else {
                (*remaining).min(self.slice_budget)
            };
            let out = exec.run_slice(self.machine, slice, &mut progress)?;
            // A cold AP can be waiting to publish while the BSP is in RX.
            // Let it reach its first batch or timer WFI before charging the
            // BSP quantum, so it cannot consume that IRQ just before WFI.
            if first_bsp
                && out.reason == ExitReason::Budget
                && out.steps != 0
                && out.steps < *remaining
                && let Some(first) = sync.first_dispatch
            {
                first.wait(self.machine)?;
            }
            self.advance_deterministic_slice(vcpu, out.retired, sync)?;
            if out.steps == 0
                && out.reason == ExitReason::Budget
                && (wake.is_stopped() || self.machine.gate.paused())
            {
                continue;
            }
            self.machine.gate.exits.fetch_add(1, Ordering::Relaxed);
            *total_retired = total_retired.wrapping_add(out.retired);
            *remaining = remaining.saturating_sub(out.steps.max(1));
            if let Some(live) = &self.telemetry {
                let (_, jit, el) = exec.stats();
                live.publish(vcpu, *total_retired, jit, el);
            }
            if first_bsp && out.reason != ExitReason::Wfi {
                first_bsp = false;
                if out.reason == ExitReason::Budget && *remaining != 0 {
                    sync.first_slice.wait(self.machine)?;
                }
            }
            match out.reason {
                ExitReason::Budget => continue,
                ExitReason::Wfi if *remaining == 0 => return Ok(ExitReason::Budget),
                ExitReason::Wfi => {
                    let mut park = || {
                        if self.realtime {
                            let poll = gic.fiq_enabled(vcpu)?.then_some(WAIT_SLICE);
                            return self.realtime_wfi(vcpu, sync, poll);
                        }
                        let mut wait = WAIT_SLICE;
                        if let Some((sync, id)) = progress {
                            if sync.first_slice.parked(self.machine, id)? {
                                progress = None;
                                wait = super::startup::FirstSlice::GRACE;
                            }
                            // A timed WFI still needs the existing post-tick
                            // rendezvous for its wakeup batch.
                            if let Some(first) = sync.first_dispatch {
                                first.progress(self.machine, id);
                            }
                        }
                        self.deterministic_wfi(vcpu, sync, wait)
                    };
                    let reason = if !time_wfi {
                        park()
                    } else if let Some(live) = &self.telemetry {
                        live.wait(vcpu, &mut exec.wfi_ns, park)
                    } else {
                        let start = std::time::Instant::now();
                        let result = park();
                        exec.wfi_ns += start.elapsed().as_nanos() as u64;
                        result
                    }?;
                    if let Some(reason) = reason {
                        return Ok(reason);
                    }
                }
                ExitReason::CpuOff => return Ok(ExitReason::CpuOff),
                other => {
                    wake.request_stop();
                    return Ok(other);
                }
            }
        }
        Ok(ExitReason::Budget)
    }

    fn run_vcpu(
        &self,
        vcpu: u16,
        initial_cpu: Option<CpuState>,
        is_bsp: bool,
        max_budget: u64,
        sync: SmpSync<'_>,
        #[cfg(test)] fault: Option<SpawnFault>,
    ) -> Result<VcpuExit, VmmError> {
        let wake = self.machine.wake();
        let exit_guard = sync.worker_exit_guard(vcpu, wake);
        let mut stop_guard = WorkerStopGuard::new(wake);
        let psci = self.machine.psci();
        let mut start_guard = sync.start_gate.as_ref().map(|g| g.guard());
        #[cfg(test)]
        match fault {
            Some(SpawnFault::PanicWorker(id)) if id == vcpu => {
                std::panic::resume_unwind(Box::new(format!("injected worker panic on vCPU {id}")));
            }
            Some(SpawnFault::PanicMonitor(id)) if id == vcpu => {
                self.machine
                    .monitor()
                    .record_with::<VmmError>(id.into(), 0, 8, || {
                        std::panic::resume_unwind(Box::new("monitor transaction"))
                    })??;
            }
            Some(SpawnFault::ErrWorker(id)) if id == vcpu => {
                return Err(VmmError::Device(format!(
                    "injected worker error on vCPU {id}"
                )));
            }
            _ => {}
        }
        let mut exec = self.new_vcpu(vcpu)?;
        let mut started = false;
        let mut total_retired = 0u64;
        let mut remaining = max_budget;
        let mut reason = ExitReason::CpuOff;

        if let Some(cpu) = initial_cpu {
            exec.replace_state(cpu)?;
            started = true;
        }
        // A cold BSP can issue CPU_ON in its first block. Wait for every host
        // executor, including powered-down CPUs, before charging guest steps.
        if let (Some(gate), Some(guard)) = (&sync.start_gate, start_guard.as_mut())
            && !gate.arrive_and_wait(guard)
        {
            wake.request_stop();
            stop_guard.disarm();
            let (exec_stats, jit_stats, _) = exec.stats();
            return Ok(VcpuExit {
                whp: exec.whp_stats(),
                exec_stats,
                jit_stats,
                exit_profile: exec.exit_profile(),
                wfi_ns: exec.wfi_ns,
                vcpu,
                reason: ExitReason::SystemOff,
                retired: 0,
                started,
                state: exec.state(),
            });
        }
        drop(start_guard.take());
        if started {
            reason =
                self.run_active_slice(vcpu, &mut exec, &mut remaining, &mut total_retired, &sync)?;
            if is_bsp {
                wake.request_stop();
            }
        }

        if !started || (!is_bsp && reason == ExitReason::CpuOff) {
            // Persistent secondary power-state loop supporting repeated CPU_ON -> CPU_OFF -> CPU_ON.
            loop {
                if wake.is_stopped() || remaining == 0 {
                    if wake.is_stopped() {
                        reason = ExitReason::SystemOff;
                    }
                    break;
                }
                let seq = wake.current_seq();
                self.machine
                    .gate
                    .checkpoint(self.machine, vcpu, || exec.state())?;
                if wake.is_stopped() {
                    break;
                }
                let Some(start) = psci.take_secondary_start(vcpu)? else {
                    let long = Duration::from_secs(60);
                    wake.wait_since(seq, if self.realtime { long } else { WAIT_SLICE })?;
                    continue;
                };
                let cpu = self.secondary_cpu_state(vcpu, start);
                // Resets registers, PC, PSTATE, SoftTLB, local JIT banks, and exclusive monitor.
                exec.replace_state(cpu)?;
                started = true;
                let out = self.run_active_slice(
                    vcpu,
                    &mut exec,
                    &mut remaining,
                    &mut total_retired,
                    &sync,
                );
                reason = out?;
                if reason != ExitReason::CpuOff {
                    break;
                }
            }
        }
        let state = exec.state();
        drop(exit_guard);
        self.machine.gate.finished(vcpu, &state)?;
        stop_guard.disarm();
        let (exec_stats, jit_stats, _) = exec.stats();
        Ok(VcpuExit {
            whp: exec.whp_stats(),
            exec_stats,
            jit_stats,
            exit_profile: exec.exit_profile(),
            wfi_ns: exec.wfi_ns,
            vcpu,
            reason,
            retired: total_retired,
            started,
            state,
        })
    }

    fn run_with_initial(
        &self,
        initial: Vec<Option<CpuState>>,
        per_vcpu_budget: u64,
    ) -> Result<SmpRunOutcome, VmmError> {
        self.run_with_initial_inner(
            initial,
            per_vcpu_budget,
            #[cfg(test)]
            None,
        )
    }

    #[cfg(test)]
    pub(crate) fn run_with_initial_hook(
        &self,
        initial: Vec<Option<CpuState>>,
        per_vcpu_budget: u64,
        fault: Option<SpawnFault>,
    ) -> Result<SmpRunOutcome, VmmError> {
        self.run_with_initial_inner(initial, per_vcpu_budget, fault)
    }

    pub(super) fn new_vcpu(&self, vcpu: u16) -> Result<VcpuExec, VmmError> {
        VcpuExec::new(
            self.kind,
            self.machine,
            vcpu,
            self.el0_trace.clone(),
            self.emit_stats || self.telemetry.is_some(),
            self.exit_profiling,
            #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
            self.shared_code_cache.clone(),
        )
    }

    fn run_with_initial_inner(
        &self,
        initial: Vec<Option<CpuState>>,
        per_vcpu_budget: u64,
        #[cfg(test)] fault: Option<SpawnFault>,
    ) -> Result<SmpRunOutcome, VmmError> {
        self.kind.validate(self.machine)?;
        if self.kind.for_machine(self.machine) != self.kind {
            return Err(VmmError::InvalidConfig(
                "ARM64 JIT unavailable with SSE2 profile on AVX2 host; select interpreter explicitly".into(),
            ));
        }
        let count = self.machine.config().vcpu_count;
        if self
            .telemetry
            .as_ref()
            .is_some_and(|t| t.len() != usize::from(count))
        {
            return Err(VmmError::InvalidConfig(
                "telemetry vCPU count mismatch".into(),
            ));
        }
        let start_count = initial.len();
        let wake = self.machine.wake();
        let _session = self.machine.gate.begin(self.machine, self.realtime)?;
        #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
        if let Some(cache) = &self.shared_code_cache {
            cache.reset_for_run()?;
        }
        let start_gate = (start_count > 1)
            .then(|| std::sync::Arc::new(StartupGate::new(start_count, wake.clone())));
        let wfi_mask = AtomicU64::new(0);
        let exited_mask = AtomicU64::new(0);
        #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
        let first_dispatch = (self.shared_code_cache.is_some() && count > 1 && !self.realtime)
            .then(super::startup::FirstSlice::default);
        #[cfg(not(all(target_arch = "x86_64", any(windows, target_os = "linux"))))]
        let first_dispatch: Option<super::startup::FirstSlice> = None;
        let first_slice = super::startup::FirstSlice::default();
        let wfi_jump_lock = Mutex::new(());
        let scoped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(usize::from(count));
                let mut first_err: Option<VmmError> = None;
                let mut spawn_guard = SpawnLoopGuard::new(start_gate.as_deref(), wake);
                for (idx, init) in initial.into_iter().enumerate() {
                    let vcpu = idx as u16;
                    #[cfg(test)]
                    match fault {
                        Some(SpawnFault::FailSpawn(id)) if id == vcpu => {
                            first_err.get_or_insert_with(|| {
                                VmmError::Device(format!("injected spawn failure for vCPU {vcpu}"))
                            });
                            break;
                        }
                        Some(SpawnFault::PanicParentBefore(id)) if id == vcpu => {
                            std::panic::resume_unwind(Box::new(format!(
                                "injected parent unwind before vCPU {vcpu}"
                            )));
                        }
                        _ => {}
                    }
                    let sync = SmpSync {
                        first_dispatch: first_dispatch.as_ref(),
                        first_slice: &first_slice,
                        wfi_mask: &wfi_mask,
                        exited_mask: &exited_mask,
                        wfi_jump_lock: &wfi_jump_lock,
                        start_gate: start_gate.clone(),
                    };
                    match std::thread::Builder::new()
                        .name(format!("arm64-vcpu-{vcpu}"))
                        .spawn_scoped(scope, move || {
                            self.run_vcpu(
                                vcpu,
                                init,
                                vcpu == 0,
                                per_vcpu_budget,
                                sync,
                                #[cfg(test)]
                                fault,
                            )
                        }) {
                        Ok(handle) => handles.push((vcpu, handle)),
                        Err(err) => {
                            first_err.get_or_insert_with(|| {
                                VmmError::Device(format!("failed to spawn vCPU {vcpu}: {err}"))
                            });
                            break;
                        }
                    }
                }
                if first_err.is_none() {
                    spawn_guard.disarm();
                }
                drop(spawn_guard);
                let mut exits = Vec::with_capacity(handles.len());
                for (vcpu, handle) in handles {
                    match handle.join() {
                        Ok(Ok(exit)) => exits.push(exit),
                        Ok(Err(err)) => {
                            wake.request_stop();
                            first_err.get_or_insert(err);
                        }
                        Err(_) => {
                            wake.request_stop();
                            first_err.get_or_insert_with(|| {
                                VmmError::Device(format!("ARM64 vCPU {vcpu} worker panicked"))
                            });
                        }
                    }
                }
                if let Some(err) = first_err {
                    Err(err)
                } else {
                    Ok(exits)
                }
            })
        }));
        // All scoped worker threads have joined before reaching this point.
        let outcomes = match scoped {
            Ok(scope_res) => self.finish_workers(scope_res)?,
            Err(payload) => {
                self.machine.monitor().clear_all_recover_poison();
                std::panic::resume_unwind(payload);
            }
        };
        let outcome = SmpRunOutcome::from_workers(outcomes);
        if self.kind == SmpEngineKind::Whp && outcome.jit_stats.native_retired == 0 {
            return Err(VmmError::Device(format!(
                "no ARM64 instructions retired in WHP, slow_steps={}",
                outcome.jit_stats.slow_steps
            )));
        }
        Ok(outcome)
    }

    /// Runs all configured vCPUs concurrently with RAII stop-and-join teardown.
    pub fn run(&self, bsp_cpu: CpuState, per_vcpu_budget: u64) -> Result<SmpRunOutcome, VmmError> {
        let count = usize::from(self.machine.config().vcpu_count);
        for idx in 1..count {
            if self.machine.psci().is_online(idx as u16)? {
                return Err(VmmError::InvalidConfig(
                    "secondary vCPU already online; use run_restored()".into(),
                ));
            }
        }
        let mut initial = vec![None; count];
        initial[0] = Some(bsp_cpu);
        self.run_with_initial(initial, per_vcpu_budget)
    }

    /// Resumes a restored SMP machine: vCPU 0 and any secondary already marked `On` in PSCI
    /// (without a pending `CPU_ON` start) immediately execute from their restored `CpuState`.
    pub fn run_restored(
        &self,
        cpus: &[CpuState],
        per_vcpu_budget: u64,
    ) -> Result<SmpRunOutcome, VmmError> {
        let count = usize::from(self.machine.config().vcpu_count);
        if cpus.len() != count {
            return Err(VmmError::InvalidConfig(format!(
                "SMP resume expected {count} CPU states, got {}",
                cpus.len()
            )));
        }
        let psci = self.machine.psci();
        let mut initial = Vec::with_capacity(count);
        for (idx, cpu) in cpus.iter().enumerate() {
            if cpu.pstate.el > 1 || (cpu.pstate.el == 0 && cpu.pstate.spsel) {
                return Err(VmmError::InvalidConfig(format!(
                    "invalid restored pstate on vCPU {idx}"
                )));
            }
            let vcpu = idx as u16;
            let resume_now =
                idx == 0 || (psci.is_online(vcpu)? && psci.secondary_start(vcpu)?.is_none());
            initial.push(resume_now.then(|| cpu.clone()));
        }
        self.run_with_initial(initial, per_vcpu_budget)
    }
}
