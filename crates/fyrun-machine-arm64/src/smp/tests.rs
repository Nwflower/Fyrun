//! Internal SMP startup-cancellation, partial-spawn, and unwind regressions (`R5-01`/`R5-02`/`R6-01`).
use super::runner::Arm64SmpRunner;
use super::vcpu_exec::{SmpEngineKind, SpawnFault};
use crate::platform::{Arm64Machine, Arm64MachineConfig, RAM_BASE};
use fyrun_types::VmmError;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::Ordering;

fn build_3vcpu_machine() -> Result<Arm64Machine, VmmError> {
    let cfg = Arm64MachineConfig::new(RAM_BASE, 4 * 1024 * 1024).with_vcpus(3);
    Arm64Machine::new(cfg)
}

fn online_0_and_2(machine: &Arm64Machine) -> Vec<Option<crate::CpuState>> {
    vec![
        Some(machine.initial_cpu_state()),
        None,
        Some(machine.initial_cpu_state()),
    ]
}

fn arm_reservation(machine: &Arm64Machine, vcpu: usize) -> Result<(), VmmError> {
    let rec = machine
        .monitor()
        .record_with(vcpu, RAM_BASE + 0x2000, 8, || Ok::<_, VmmError>(42))??;
    assert_eq!(rec, 42);
    assert_eq!(machine.monitor().active_flag().load(Ordering::SeqCst), 1);
    Ok(())
}

#[test]
fn r5_01_and_r5_02_partial_spawn_and_offline_intermediate_cancel_cleanly() -> Result<(), VmmError> {
    // R5-02: vCPU 0 and vCPU 2 online, vCPU 1 offline; fail spawning vCPU 2 after vCPU 0 started.
    let machine = build_3vcpu_machine()?;
    arm_reservation(&machine, 0)?;
    let runner = Arm64SmpRunner::new(&machine, SmpEngineKind::Interpreter);
    let res = runner.run_with_initial_hook(
        online_0_and_2(&machine),
        1000,
        Some(SpawnFault::FailSpawn(2)),
    );
    assert!(
        matches!(res, Err(VmmError::Device(ref msg)) if msg.contains("injected spawn failure")),
        "expected injected spawn error, got {res:?}"
    );
    assert_eq!(machine.monitor().active_flag().load(Ordering::SeqCst), 0);

    // Fail spawning offline intermediate vCPU 1 while vCPU 0 is already waiting on the gate.
    let machine2 = build_3vcpu_machine()?;
    let runner2 = Arm64SmpRunner::new(&machine2, SmpEngineKind::Interpreter);
    let res2 = runner2.run_with_initial_hook(
        online_0_and_2(&machine2),
        1000,
        Some(SpawnFault::FailSpawn(1)),
    );
    assert!(matches!(res2, Err(VmmError::Device(_))));
    assert_eq!(machine2.monitor().active_flag().load(Ordering::SeqCst), 0);

    // R5-01 via actual runner production ascending join order: worker panic on vCPU 2.
    let machine3 = build_3vcpu_machine()?;
    arm_reservation(&machine3, 2)?;
    let runner3 = Arm64SmpRunner::new(&machine3, SmpEngineKind::Interpreter);
    let res3 = runner3.run_with_initial_hook(
        online_0_and_2(&machine3),
        1000,
        Some(SpawnFault::PanicWorker(2)),
    );
    assert!(
        matches!(res3, Err(VmmError::Device(ref msg)) if msg.contains("vCPU 2 worker panicked")),
        "expected worker panic error, got {res3:?}"
    );
    assert!(machine3.wake().is_stopped());
    assert_eq!(machine3.monitor().active_flag().load(Ordering::SeqCst), 0);

    // R5-01 via actual runner production ascending join order: worker Err on vCPU 2.
    let machine4 = build_3vcpu_machine()?;
    arm_reservation(&machine4, 2)?;
    let runner4 = Arm64SmpRunner::new(&machine4, SmpEngineKind::Interpreter);
    let res4 = runner4.run_with_initial_hook(
        online_0_and_2(&machine4),
        1000,
        Some(SpawnFault::ErrWorker(2)),
    );
    assert!(
        matches!(res4, Err(VmmError::Device(ref msg)) if msg.contains("injected worker error on vCPU 2")),
        "expected worker error, got {res4:?}"
    );
    assert!(machine4.wake().is_stopped());
    assert_eq!(machine4.monitor().active_flag().load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn r6_01_parent_unwind_during_spawn_loop_clears_reservations_and_stops() -> Result<(), VmmError> {
    let machine = build_3vcpu_machine()?;
    arm_reservation(&machine, 2)?;
    let runner = Arm64SmpRunner::new(&machine, SmpEngineKind::Interpreter);
    let res = catch_unwind(AssertUnwindSafe(|| {
        runner.run_with_initial_hook(
            online_0_and_2(&machine),
            1000,
            Some(SpawnFault::PanicParentBefore(2)),
        )
    }));
    assert!(res.is_err(), "expected parent unwind to propagate");
    assert!(machine.wake().is_stopped());
    assert_eq!(machine.monitor().active_flag().load(Ordering::SeqCst), 0);
    Ok(())
}

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
#[test]
fn live_slice_counters_match_joined_workers() -> Result<(), VmmError> {
    use super::LiveTelemetry;
    use fyrun_types::{Gpa, GuestMemory};
    use std::sync::Arc;
    for engine in [SmpEngineKind::Interpreter, SmpEngineKind::Jit] {
        let m = build_3vcpu_machine()?;
        let cpu = m.initial_cpu_state();
        m.memory()
            .write_gpa(Gpa(cpu.pc), &0x1400_0000u32.to_le_bytes())?;
        let live = Arc::new(LiveTelemetry::new(3));
        let out = Arm64SmpRunner::new(&m, engine)
            .with_telemetry(Some(live.clone()))
            .with_slice_budget(64)
            .run(cpu, 192)?;
        let samples = live.snapshot();
        assert_eq!(out.exec_stats.retired, 192);
        assert_eq!(samples[0].el1_slices, 3);
        assert_eq!(samples[0].el0_slices, 0);
        for exit in &out.vcpus {
            let sample = samples[usize::from(exit.vcpu)];
            assert_eq!(sample.retired, exit.retired);
            assert_eq!(sample.jit, exit.jit_stats);
        }
        let j = out.jit_stats;
        if engine == SmpEngineKind::Jit {
            assert_eq!(j.native_retired, 192);
            assert_eq!(j.native_entries, 3);
            assert_eq!(j.chained_transitions, 189);
            assert_eq!(j.compiled_blocks, 1);
            assert!(j.emitted_hot_bytes > 0 && j.emitted_cold_bytes > 0);
            assert_eq!(
                j.emitted_code_bytes,
                j.emitted_hot_bytes + j.emitted_cold_bytes
            );
        } else {
            assert_eq!(j, Default::default());
        }
    }
    Ok(())
}

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
#[test]
fn exit_profiling_is_opt_in_and_sums_parked_workers() -> Result<(), VmmError> {
    use crate::ExitReasonBucket::UnsupportedIntExt;
    use crate::platform::psci::PSCI_CPU_ON_64;
    use fyrun_types::{Gpa, GuestMemory};
    use std::sync::Arc;

    for (enabled, sample) in [(false, false), (true, false), (true, true)] {
        let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20).with_vcpus(2))?;
        let bsp = m.initial_cpu_state();
        let mut ap = bsp.clone();
        ap.pc += 8;
        let crc = 0x9ac2_4c26u32;
        // Both workers execute CRC32X. BSP parks until the AP exhausts its budget.
        let words = [crc, 0xd503_207f, crc, crc, crc];
        m.memory()
            .write_gpa(Gpa(bsp.pc), &words.map(u32::to_le_bytes).concat())?;
        let mut args = [0; 31];
        args[..3].copy_from_slice(&[PSCI_CPU_ON_64, 1, ap.pc]);
        m.psci().handle(0, &mut args)?;
        assert!(m.psci().take_secondary_start(1)?.is_some());
        let live = sample.then(|| Arc::new(super::LiveTelemetry::new(2)));
        let mut runner = Arm64SmpRunner::new(&m, SmpEngineKind::Jit).with_telemetry(live.clone());
        if enabled {
            runner = runner.with_exit_profiling(true);
        }
        let out = runner.run_restored(&[bsp, ap], 3)?;
        if !enabled {
            assert!(out.exit_profile.is_none());
            assert!(out.vcpus.iter().all(|v| v.exit_profile.is_none()));
            assert_eq!(out.total_wfi_ns, 0);
            continue;
        }
        for v in &out.vcpus {
            assert_eq!(
                v.exit_profile.map(|p| p.total()),
                Some(v.jit_stats.slow_steps)
            );
        }
        let profile = out
            .exit_profile
            .ok_or_else(|| VmmError::Device("missing profile".into()))?;
        assert_eq!(profile.total(), out.jit_stats.slow_steps);
        assert_eq!(profile.top_slow_opcodes()[0], (UnsupportedIntExt, crc, 4));
        assert!(out.total_wfi_ns > 0);
        assert_eq!(out.total_wfi_ns, out.vcpus[0].wfi_ns);
        if let Some(live) = live {
            assert_eq!(out.total_wfi_ns, live.snapshot()[0].wfi_ns);
        }
    }
    Ok(())
}

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
#[test]
fn shutdown_stats_do_not_require_a_sampler() -> Result<(), VmmError> {
    use fyrun_types::{Gpa, GuestMemory};
    for enabled in [false, true] {
        let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20))?;
        let mut cpu = m.initial_cpu_state();
        cpu.x[1] = RAM_BASE + 0x2000;
        let words = [0xf940_0020u32, 0x17ff_ffff]; // LDR X0,[X1]; B -4
        m.memory()
            .write_gpa(Gpa(cpu.pc), &words.map(u32::to_le_bytes).concat())?;
        let out = Arm64SmpRunner::new(&m, SmpEngineKind::Jit)
            .with_jit_stats(enabled)
            .run(cpu, 128)?;
        let j = out.jit_stats;
        assert_eq!(out.exec_stats.retired, 128);
        assert_eq!(j.native_retired + j.slow_steps, 128);
        if enabled || cfg!(feature = "jit-stats") {
            assert!(j.fast_hits > 0 && j.chained_transitions > 0 && j.native_entries > 0);
            assert!(j.emitted_code_bytes > 0);
        } else {
            assert_eq!(
                (
                    j.native_entries,
                    j.compile_ns,
                    j.emitted_code_bytes,
                    j.host_cycles
                ),
                (0, 0, 0, 0)
            );
        }
    }
    Ok(())
}

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
mod shared_jit {
    use super::*;
    use crate::smp::{JitStats, vcpu_exec::VcpuExec};
    use fyrun_jit::SharedCodeCache;
    use fyrun_types::{Gpa, GuestMemory};
    use std::sync::{Arc, Barrier};

    const RAM_SIZE: usize = 4 << 20;
    const MAIN: u64 = RAM_BASE + 0x10000;
    const TARGET: u64 = MAIN + 0x4000;
    const PATCH: u64 = MAIN + 0x8000;
    const PRESSURE: u64 = MAIN + 0xc000;

    struct Workers {
        machine: Arm64Machine,
        cpus: Vec<VcpuExec>,
    }

    impl Workers {
        fn new(kind: SmpEngineKind, count: u16, arena: Option<usize>) -> Result<Self, VmmError> {
            let mut cfg = Arm64MachineConfig::new(RAM_BASE, RAM_SIZE as u64).with_vcpus(count);
            cfg.exec_config.jit_code_cache_mib = 16;
            let machine = Arm64Machine::new(cfg)?;
            let mut runner = Arm64SmpRunner::new(&machine, kind).with_jit_stats(true);
            if kind == SmpEngineKind::Jit
                && let Some(size) = arena
            {
                runner = runner.with_shared_code_cache(Arc::new(SharedCodeCache::new(size)?));
            }
            let mut cpus = Vec::new();
            for id in 0..count {
                let mut cpu = runner.new_vcpu(id)?;
                let mut state = machine.initial_cpu_state();
                state.pc = MAIN;
                state.x[0] = u64::from(id);
                state.x[1] = RAM_BASE + 0x20000 + 64 * u64::from(id);
                state.x[9] = TARGET;
                state.x[10] = if arena == Some(4096) { PRESSURE } else { MAIN };
                state.x[11] = MAIN;
                state.x[12] = TARGET + 0x100;
                cpu.replace_state(state)?;
                cpus.push(cpu);
            }
            Ok(Self { machine, cpus })
        }

        fn code(&self, pa: u64, words: &[u32]) -> Result<(), VmmError> {
            let bytes: Vec<_> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
            self.machine.memory().write_gpa(Gpa(pa), &bytes)
        }

        // Fixed guest budgets with a join between phases. The normal BSP
        // shutdown policy may stop a secondary before its final instruction.
        fn run(&mut self, budgets: &[u64]) -> Result<(), VmmError> {
            assert_eq!(self.cpus.len(), budgets.len());
            let start = Barrier::new(budgets.len());
            let (machine, start) = (&self.machine, &start);
            std::thread::scope(|scope| {
                let mut handles = Vec::new();
                for (cpu, &budget) in self.cpus.iter_mut().zip(budgets) {
                    handles.push(scope.spawn(move || {
                        start.wait();
                        cpu.run_slice(machine, budget, &mut None)
                    }));
                }
                for (handle, &budget) in handles.into_iter().zip(budgets) {
                    let out = handle
                        .join()
                        .map_err(|_| VmmError::Device("shared cache worker panicked".into()))??;
                    assert_eq!((out.steps, out.retired), (budget, budget));
                }
                Ok(())
            })
        }

        fn stats(&self) -> JitStats {
            let mut sum = JitStats::default();
            for cpu in &self.cpus {
                sum += cpu.stats().1;
            }
            sum
        }

        fn compare(&self, other: &Self) -> Result<(), VmmError> {
            for (jit, vm) in self.cpus.iter().zip(&other.cpus) {
                assert_eq!(jit.state(), vm.state());
            }
            let mut a = vec![0; RAM_SIZE];
            let mut b = vec![0; RAM_SIZE];
            self.machine.memory().read_gpa(Gpa(RAM_BASE), &mut a)?;
            other.machine.memory().read_gpa(Gpa(RAM_BASE), &mut b)?;
            assert_eq!(a.iter().zip(b).position(|(x, y)| *x != y), None);
            Ok(())
        }
    }

    #[test]
    fn default_jit_workers_use_private_arenas() -> Result<(), VmmError> {
        for count in [1, 4] {
            let mut workers = Workers::new(SmpEngineKind::Jit, count, None)?;
            assert!(workers.cpus.iter().all(VcpuExec::has_private_jit_cache));
            workers.code(MAIN, &[0x1400_0000])?;
            workers.run(&vec![128; usize::from(count)])?;
            assert_eq!(workers.stats().compiled_blocks, u64::from(count));
        }
        Ok(())
    }

    #[test]
    fn shared_runner_refetches_code_after_host_edits_between_runs() -> Result<(), VmmError> {
        let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, RAM_SIZE as u64))?;
        let runner = Arm64SmpRunner::new(&m, SmpEngineKind::Jit)
            .with_shared_code_cache(Arc::new(SharedCodeCache::new(4096)?));
        for (word, expected) in [(0x9100_0400u32, 1), (0x9100_1c00, 7)] {
            let mut cpu = m.initial_cpu_state();
            cpu.x[0] = 0;
            m.memory().write_gpa(Gpa(cpu.pc), &word.to_le_bytes())?;
            let out = runner.run(cpu, 1)?;
            assert_eq!(out.jit_stats.compiled_blocks, 1);
            assert_eq!(out.vcpus[0].state.x[0], expected);
        }
        Ok(())
    }

    #[test]
    fn four_workers_publish_each_block_once() -> Result<(), VmmError> {
        let workload = |kind, count| -> Result<Workers, VmmError> {
            let mut w = Workers::new(kind, count, (count > 1).then_some(16 << 20))?;
            // BLR X9; STR X0,[X1]; B start. Each CPU writes a separate cache line.
            w.code(MAIN, &[0xd63f_0120, 0xf900_0020, 0x17ff_fffe])?;
            w.code(TARGET, &[0x9100_0400, 0xd65f_03c0])?;
            w.run(&vec![1000; count as usize])?;
            Ok(w)
        };
        let single = workload(SmpEngineKind::Jit, 1)?.stats();
        let mut four = workload(SmpEngineKind::Jit, 4)?;
        four.compare(&workload(SmpEngineKind::Interpreter, 4)?)?;
        let total = four.stats();
        println!(
            "blocks 1c={} 4c={}, emitted 1c={} 4c={}",
            single.compiled_blocks,
            total.compiled_blocks,
            single.emitted_code_bytes,
            total.emitted_code_bytes
        );
        assert!(single.compiled_blocks >= 3);
        assert!(total.compiled_blocks < 2 * single.compiled_blocks);
        assert_eq!(total.compiled_blocks, single.compiled_blocks);
        assert_eq!(
            total.emitted_code_bytes,
            total.emitted_hot_bytes + total.emitted_cold_bytes
        );
        assert!(total.emitted_code_bytes > 0);
        for (id, cpu) in four.cpus.iter().enumerate() {
            assert_eq!(cpu.state().x[0], 200 + id as u64);
            assert!(cpu.stats().1.native_retired >= 990);
        }
        let state = four.cpus[3].state();
        four.cpus[3].replace_state(state)?;
        four.run(&[1000; 4])?;
        assert_eq!(four.stats().compiled_blocks, total.compiled_blocks);
        assert_eq!(four.stats().cache_flushes, 0);
        Ok(())
    }

    #[test]
    fn restored_runner_reports_shared_bytes_once() -> Result<(), VmmError> {
        use crate::platform::psci::PSCI_CPU_ON_64;
        use crate::smp::LiveTelemetry;
        let m =
            Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, RAM_SIZE as u64).with_vcpus(4))?;
        let cpu = m.initial_cpu_state();
        m.memory()
            .write_gpa(Gpa(cpu.pc), &0x1400_0000u32.to_le_bytes())?;
        for id in 1..4 {
            let mut args = [0; 31];
            args[..3].copy_from_slice(&[PSCI_CPU_ON_64, id, cpu.pc]);
            m.psci().handle(0, &mut args)?;
            assert!(m.psci().take_secondary_start(id as u16)?.is_some());
        }
        let live = Arc::new(LiveTelemetry::new(4));
        let out = Arm64SmpRunner::new(&m, SmpEngineKind::Jit)
            .with_shared_code_cache(Arc::new(SharedCodeCache::new(16 << 20)?))
            .with_telemetry(Some(live.clone()))
            .run_restored(&vec![cpu; 4], 1024)?;
        assert!(out.vcpus.iter().all(|v| v.started));
        assert_eq!(out.jit_stats.compiled_blocks, 1);
        let samples = live.snapshot();
        let bytes = samples
            .iter()
            .map(|v| v.jit.emitted_code_bytes)
            .sum::<u64>();
        assert_eq!(bytes, out.jit_stats.emitted_code_bytes);
        assert!(bytes > 0);
        assert_eq!(
            samples
                .iter()
                .filter(|s| s.jit.emitted_code_bytes != 0)
                .count(),
            1
        );
        Ok(())
    }

    #[test]
    fn concurrent_code_write_ic_ivau_and_arena_reuse() -> Result<(), VmmError> {
        for size in [65536, 4096] {
            let mut jit = Workers::new(SmpEngineKind::Jit, 4, Some(size))?;
            let mut vm = Workers::new(SmpEngineKind::Interpreter, 4, Some(size))?;
            for w in [&jit, &vm] {
                // MOV X2,#32; BLR X9; SUBS X2,#1; B.NE call; BR X12.
                w.code(
                    MAIN,
                    &[
                        0xd280_0402,
                        0xd63f_0120,
                        0xf100_0442,
                        0x54ff_ffc1,
                        0xd61f_0180,
                    ],
                )?;
                w.code(TARGET, &[0x9100_0400, 0xd65f_03c0])?;
                // The readers loop on the same physical page being patched,
                // without consuming the changed instruction until the next phase.
                w.code(
                    TARGET + 0x100,
                    &[0xd280_4003, 0xf100_0463, 0x54ff_ffe1, 0xd61f_0140],
                )?;
                // STR W4,[X9]; DC CVAU; DSB ISH; IC IVAU; DSB ISH; ISB; BR X10.
                w.code(
                    PATCH,
                    &[
                        0xb900_0124,
                        0xd50b_7b29,
                        0xd503_3b9f,
                        0xd50b_7529,
                        0xd503_3b9f,
                        0xd503_3fdf,
                        0xd61f_0140,
                    ],
                )?;
                // 128 distinct conditional block ends then BR X11 back to MAIN.
                w.code(PRESSURE, &[0xb500_005f; 128])?;
                w.code(PRESSURE + 512, &[0xd61f_0160])?;
            }
            for round in 0..6 {
                for w in [&mut jit, &mut vm] {
                    w.run(&[162; 4])?;
                    let mut writer = w.cpus[3].state();
                    writer.pc = PATCH;
                    writer.x[4] = if round % 2 == 0 {
                        0x9100_1c00
                    } else {
                        0x9100_0400
                    };
                    w.cpus[3].replace_state(writer)?;
                    w.run(&[1026, 1026, 1026, 7])?;
                    if size == 4096 {
                        w.run(&[129; 4])?;
                    }
                }
                jit.compare(&vm)?;
            }
            let stats = jit.stats();
            println!(
                "arena={size} resets={} flushes={} chains={}",
                stats.arena_resets, stats.cache_flushes, stats.chained_transitions
            );
            assert!(stats.chained_transitions > 100);
            if size == 4096 {
                assert!(stats.arena_resets > 6);
                // An arena reset can already evict TARGET before the writer patches it,
                // allowing shared-cache IC_CLEAN to elide a redundant remote broadcast.
                assert!((1..=6).contains(&jit.machine.tlbi_broadcast_hub().ic_epoch()));
            } else {
                assert_eq!(jit.machine.tlbi_broadcast_hub().ic_epoch(), 6);
                assert_eq!(stats.arena_resets, 0);
                assert!(stats.cache_flushes >= 6);
            }
            for (id, cpu) in jit.cpus.iter().enumerate() {
                assert_eq!(cpu.state().x[0], id as u64 + 32 * 3 * (1 + 7));
            }
        }
        Ok(())
    }
}
