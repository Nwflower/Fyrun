//! Engine-agnostic per-vCPU execution handle and outcome types for `Arm64SmpRunner`.
use crate::platform::Arm64Machine;
use crate::platform::machine::Arm64VcpuPlatform;
use crate::{CpuState, ExitProfile, ExitReason, Interpreter, RunOutcome, TranslationMode};
use vmm_contracts::VmmError;

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SpawnFault {
    FailSpawn(u16),
    PanicParentBefore(u16),
    PanicWorker(u16),
    PanicMonitor(u16),
    ErrWorker(u16),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmpEngineKind {
    Interpreter,
    #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
    Jit,
}

#[derive(Debug, Clone)]
pub struct VcpuExit {
    pub vcpu: u16,
    pub reason: ExitReason,
    pub retired: u64,
    pub started: bool,
    pub state: CpuState,
    pub exec_stats: crate::ExecutionStats,
    pub jit_stats: super::JitStats,
    pub exit_profile: Option<ExitProfile>,
    /// Host time parked in WFI when profiling or live telemetry was enabled.
    pub wfi_ns: u64,
}

#[derive(Debug, Clone)]
pub struct SmpRunOutcome {
    pub vcpus: Vec<VcpuExit>,
    pub exec_stats: crate::ExecutionStats,
    pub jit_stats: super::JitStats,
    pub exit_profile: Option<ExitProfile>,
    /// Sum across workers, which can exceed wall time.
    pub total_wfi_ns: u64,
}

const INITIAL_BATCH: u64 = 2048;

pub(super) struct VcpuExec {
    engine: Engine,
    batch: u64,
    pub(super) wfi_ns: u64,
}

enum Engine {
    Interp(Box<Interpreter<Arm64VcpuPlatform>>),
    #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
    Jit(Box<crate::jit::Tier1JitEngine<Arm64VcpuPlatform>>),
}

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
fn construct_jit<T>(
    trace: Option<std::sync::Arc<crate::El0Trace>>,
    build: impl FnOnce() -> T,
) -> T {
    use crate::{El0Trace, trace::INITIAL_TRACE};
    use std::sync::Arc;
    struct Restore(Option<Arc<El0Trace>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            INITIAL_TRACE.set(self.0.take());
        }
    }
    let _restore = Restore(INITIAL_TRACE.replace(trace));
    build()
}

impl VcpuExec {
    pub(super) fn new(
        kind: SmpEngineKind,
        machine: &Arm64Machine,
        vcpu: u16,
        trace: Option<std::sync::Arc<crate::El0Trace>>,
        _telemetry_enabled: bool,
        _exit_profiling: bool,
        #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))] cache: Option<
            std::sync::Arc<crate::jit::SharedCodeCache>,
        >,
    ) -> Result<Self, VmmError> {
        let cfg = machine.config().exec_config;
        let plat = machine.vcpu_platform(vcpu)?;
        let engine = match kind {
            SmpEngineKind::Interpreter => {
                let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, plat, vcpu)?;
                vm.set_el0_trace(trace);
                Engine::Interp(Box::new(vm))
            }
            #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
            SmpEngineKind::Jit => {
                use crate::jit::Tier1JitEngine;
                let mut jit = construct_jit(trace, || match cache {
                    Some(shared) => Tier1JitEngine::new_shared(cfg, plat, vcpu, shared),
                    None => Tier1JitEngine::new(cfg, plat, vcpu),
                })?;
                if _telemetry_enabled {
                    jit.enable_telemetry();
                }
                jit.set_exit_profiling(_exit_profiling);
                jit.set_host_simd_cap(machine.host_simd_cap());
                Engine::Jit(Box::new(jit))
            }
        };
        Ok(Self {
            engine,
            batch: INITIAL_BATCH,
            wfi_ns: 0,
        })
    }

    #[cfg(all(test, target_arch = "x86_64", any(windows, target_os = "linux")))]
    pub(super) fn has_private_jit_cache(&self) -> bool {
        matches!(&self.engine, Engine::Jit(jit) if jit.has_private_cache())
    }

    pub(super) fn exit_profile(&self) -> Option<ExitProfile> {
        match &self.engine {
            Engine::Interp(_) => None,
            #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
            Engine::Jit(jit) => jit.enabled_exit_profile(),
        }
    }

    pub(super) fn stats(&self) -> (crate::ExecutionStats, super::JitStats, u8) {
        match &self.engine {
            Engine::Interp(vm) => (vm.stats(), Default::default(), vm.state().pstate.el),
            #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
            Engine::Jit(jit) => (jit.execution_stats(), jit.stats(), jit.state().pstate.el),
        }
    }

    pub(super) fn replace_state(&mut self, state: CpuState) -> Result<(), VmmError> {
        self.batch = INITIAL_BATCH;
        match &mut self.engine {
            Engine::Interp(vm) => vm.replace_state(state),
            #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
            Engine::Jit(jit) => jit.replace_state(state),
        }
    }

    // A slice can consist entirely of expensive MMIO exits. Poll for host
    // cancellation between engine batches without advancing the scheduler
    // or changing the guest's total step/retirement accounting.
    pub(super) fn run_slice(
        &mut self,
        machine: &Arm64Machine,
        budget: u64,
        progress: &mut Option<(&super::runner::SmpSync<'_>, u16)>,
    ) -> Result<RunOutcome, VmmError> {
        use std::time::{Duration, Instant};
        let mut total = RunOutcome {
            reason: ExitReason::Budget,
            steps: 0,
            retired: 0,
        };
        while total.steps < budget && !machine.wake().is_stopped() && !machine.gate.paused() {
            let start = Instant::now();
            let limit = self.batch.min(budget - total.steps);
            let out = self.run(limit)?;
            let elapsed = start.elapsed();
            // The scheduler handles first WFI progress when parking.
            if out.reason != ExitReason::Wfi
                && (out.retired != 0 || out.reason != ExitReason::Budget)
                && let Some((sync, id)) = progress.take()
            {
                sync.first_slice.progress(machine, id);
                if let Some(first) = sync.first_dispatch {
                    first.progress(machine, id);
                }
            }
            total.steps += out.steps;
            total.retired = total.retired.wrapping_add(out.retired);
            total.reason = out.reason;
            if out.reason != ExitReason::Budget || out.steps == 0 {
                break;
            }
            // Grow quickly on native chains. Shrink after expensive I/O.
            // A short slice tail is not evidence of a fast full batch.
            if elapsed < Duration::from_millis(2) && limit == self.batch {
                self.batch = (self.batch * 2).min(65_536);
            } else if elapsed > Duration::from_millis(10) {
                self.batch = (self.batch / 2).max(128);
            }
        }
        Ok(total)
    }

    fn run(&mut self, budget: u64) -> Result<RunOutcome, VmmError> {
        match &mut self.engine {
            Engine::Interp(vm) => vm.run(budget),
            #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
            Engine::Jit(jit) => jit.run(budget),
        }
    }

    pub(super) fn state(&self) -> CpuState {
        match &self.engine {
            Engine::Interp(vm) => vm.state().clone(),
            #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
            Engine::Jit(jit) => jit.state().clone(),
        }
    }

    pub(super) fn platform(&self) -> &Arm64VcpuPlatform {
        match &self.engine {
            Engine::Interp(vm) => vm.platform(),
            #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
            Engine::Jit(jit) => jit.platform(),
        }
    }
}

#[cfg(test)]
#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
#[test]
fn native_smp_worker_applies_sse2_before_first_block() -> Result<(), VmmError> {
    use crate::platform::{Arm64MachineBackends, Arm64MachineConfig, RAM_BASE};
    use vmm_contracts::{Gpa, GuestMemory};
    let profile = vmm_host::parse_tuning_profile(
        r#"{"schema":1,"id":"smp-baseline","host_simd_cap":"sse2"}"#,
    )?;
    let m = Arm64Machine::new_with_backends(
        Arm64MachineConfig::new(RAM_BASE, 4 << 20).with_vcpus(2),
        Arm64MachineBackends {
            tuning_profile: Some(profile),
            ..Default::default()
        },
    )?;
    // Exercise the actual JIT constructor even on AVX2 hosts whose runner
    // normally chooses the interpreter for this profile.
    let mut worker = VcpuExec::new(SmpEngineKind::Jit, &m, 1, None, false, false, None)?;
    let mut cpu = m.initial_cpu_state();
    cpu.sys.cpacr_el1 = 3 << 20;
    m.memory()
        .write_gpa(Gpa(cpu.pc), &0x1f42_0c20u32.to_le_bytes())?; // FMADD
    worker.replace_state(cpu)?;
    assert_eq!(worker.run(1)?.retired, 1);
    assert!(matches!(&worker.engine, Engine::Jit(jit) if jit.stats().slow_steps == 1));
    Ok(())
}
