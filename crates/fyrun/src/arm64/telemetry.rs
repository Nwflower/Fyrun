//! ARM64 execution counters. Append the summary after joining the sampler.
use super::run::{Result, combine, err};
use fyrun_machine_arm64::smp::{JitStats, LiveTelemetry, VcpuSample};
use fyrun_machine_arm64::{
    DispatchBailReason, ExecutionStats, ExitEdge, ExitProfile, ExitReasonBucket, SmpRunOutcome,
};
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub(super) fn emit_stats(outcome: &SmpRunOutcome, elapsed: Duration) {
    eprintln!(
        "{}",
        stats_line(outcome.exec_stats, outcome.jit_stats, elapsed)
    );
    if let Some(profile) = &outcome.exit_profile {
        eprintln!("{}", profile_line(profile, outcome.total_wfi_ns));
    }
}

fn stats_line(e: ExecutionStats, j: JitStats, elapsed: Duration) -> String {
    format!(
        "[fyrun] jit_stats guest_insns={} compiled_blocks={} fast_tlb_hits={} fast_tlb_misses={} slow_steps={} cache_flushes={} arena_resets={} chained_transitions={} native_entries={} emitted_code_bytes={} compile_ms={:.6} native_retired={} slow_exits={} tlb_invalidations={} host_cycles={} smp_guarded_entries={} total_ms={:.6}",
        e.retired,
        j.compiled_blocks,
        j.fast_hits,
        j.fast_misses,
        j.slow_steps,
        j.cache_flushes,
        j.arena_resets,
        j.chained_transitions,
        j.native_entries,
        j.emitted_code_bytes,
        j.compile_ns as f64 / 1e6,
        j.native_retired,
        j.slow_steps,
        e.tlb_invalidations,
        j.host_cycles,
        j.smp_guarded_entries,
        elapsed.as_secs_f64() * 1e3
    )
}

fn buckets(profile: &ExitProfile) -> impl Iterator<Item = (&'static str, u64)> {
    ExitReasonBucket::ALL.into_iter().filter_map(|bucket| {
        let count = profile.count(bucket);
        (count != 0).then_some((bucket.name(), count))
    })
}

fn profile_line(profile: &ExitProfile, wfi_ns: u64) -> String {
    fn list(items: impl Iterator<Item = String>) -> String {
        let items = items.collect::<Vec<_>>();
        if items.is_empty() {
            "none".into()
        } else {
            items.join(",")
        }
    }
    let counts = list(buckets(profile).map(|(name, count)| format!("{name}:{count}")));
    let top = list(
        profile
            .top_slow_opcodes()
            .into_iter()
            .take(16)
            .map(|(bucket, word, hits)| format!("{}:{word:#010x}:{hits}", bucket.name())),
    );
    format!(
        "[fyrun] exit_profile total={} wfi_ms={:.3} buckets={counts} top={top} truncated={}",
        profile.total(),
        wfi_ns as f64 / 1e6,
        profile.slow_opcodes_truncated()
    )
}

fn named_counts<const N: usize>(
    names: [&'static str; N],
    counts: [u64; N],
) -> std::collections::BTreeMap<&'static str, u64> {
    names
        .into_iter()
        .zip(counts)
        .filter(|&(_, count)| count != 0)
        .collect()
}

fn summary(writer: &mut impl Write, elapsed: Duration, outcome: &SmpRunOutcome) -> Result<()> {
    let profile = outcome.exit_profile.unwrap_or_default();
    let counts: std::collections::BTreeMap<_, _> = buckets(&profile).collect();
    let top: Vec<_> = profile.top_slow_opcodes().into_iter().map(|(bucket, word, hits)| {
        serde_json::json!({"bucket":bucket.name(), "word":format!("{word:#010x}"), "hits":hits})
    }).collect();
    let line = serde_json::json!({
        "event":"summary",
        "elapsed_ms":elapsed.as_secs_f64() * 1e3,
        "total_wfi_ms":outcome.total_wfi_ns as f64 / 1e6,
        "exit_total":profile.total(),
        "exit_truncated":profile.slow_opcodes_truncated(),
        "exit_buckets":counts,
        "exit_edges":named_counts(ExitEdge::ALL.map(ExitEdge::name), profile.edge_counts),
        "atomic_edges":named_counts(ExitEdge::ALL.map(ExitEdge::name), profile.atomic_edge_counts),
        "atomic_modes":named_counts(["lockfree", "guarded"], profile.atomic_mode_counts),
        "dispatch_bails":named_counts(DispatchBailReason::ALL.map(DispatchBailReason::name), profile.dispatch_bail_counts),
        "guarded_sources":named_counts(
            ["fast_native_denied", "head_excl_rekey", "head_excl_second_lookup_hit"],
            profile.guarded_source_counts,
        ),
        "top_slow_opcodes":top,
    });
    writeln!(writer, "{line}")
        .and_then(|()| writer.flush())
        .map_err(err)
}

fn sample(
    writer: &mut impl Write,
    elapsed: Duration,
    samples: &[VcpuSample],
    previous: &mut VcpuSample,
) -> Result<()> {
    let mut now = VcpuSample::default();
    let mut per_vcpu = Vec::with_capacity(samples.len());
    for cpu in samples {
        now.retired += cpu.retired;
        now.jit += cpu.jit;
        now.wfi_ns += cpu.wfi_ns;
        now.el0_slices += cpu.el0_slices;
        now.el1_slices += cpu.el1_slices;
        per_vcpu.push(cpu.retired);
    }
    let (j, p) = (now.jit, previous.jit);
    let el0 = now.el0_slices - previous.el0_slices;
    let el1 = now.el1_slices - previous.el1_slices;
    let line = serde_json::json!({
        "event":"sample",
        "elapsed_s":elapsed.as_secs_f64(),
        "delta_retired":now.retired-previous.retired,
        "total_retired":now.retired,
        "delta_compiled_blocks":j.compiled_blocks-p.compiled_blocks,
        "delta_compile_ms":(j.compile_ns-p.compile_ns) as f64/1e6,
        "delta_slow_steps":j.slow_steps-p.slow_steps,
        "delta_fast_hits":j.fast_hits-p.fast_hits,
        "delta_fast_misses":j.fast_misses-p.fast_misses,
        "delta_native_entries":j.native_entries-p.native_entries,
        "delta_chained_transitions":j.chained_transitions-p.chained_transitions,
        "delta_cache_flushes":j.cache_flushes-p.cache_flushes,
        "delta_arena_resets":j.arena_resets-p.arena_resets,
        "hot_bytes":j.emitted_hot_bytes,
        "cold_bytes":j.emitted_cold_bytes,
        "delta_wfi_ms":now.wfi_ns.saturating_sub(previous.wfi_ns) as f64/1e6,
        "el0_ratio":el0 as f64/(el0+el1).max(1) as f64,
        "vcpu_retired":per_vcpu,
    });
    writeln!(writer, "{line}")
        .and_then(|()| writer.flush())
        .map_err(err)?;
    *previous = now;
    Ok(())
}

pub(super) fn run(
    path: Option<&Path>,
    cpus: u16,
    execute: impl FnOnce(Option<Arc<LiveTelemetry>>) -> Result<SmpRunOutcome>,
) -> Result<SmpRunOutcome> {
    let Some(path) = path else {
        return execute(None);
    };
    let file = File::create_new(path).map_err(err)?;
    with_sampler(file, cpus, |live| execute(Some(live)))
}

struct Stop<'a> {
    done: Arc<AtomicBool>,
    wake: &'a (Mutex<()>, Condvar),
}

impl Drop for Stop<'_> {
    fn drop(&mut self) {
        // Pair the predicate change with the wait lock to avoid a lost wake.
        let _guard = self.wake.0.lock().unwrap_or_else(|p| p.into_inner());
        self.done.store(true, Ordering::Release);
        self.wake.1.notify_one();
    }
}

fn with_sampler(
    mut writer: impl Write + Send,
    cpus: u16,
    execute: impl FnOnce(Arc<LiveTelemetry>) -> Result<SmpRunOutcome>,
) -> Result<SmpRunOutcome> {
    let live = Arc::new(LiveTelemetry::new(cpus));
    let wake = (Mutex::new(()), Condvar::new());
    let done = Arc::new(AtomicBool::new(false));
    let start = Instant::now();
    let outcome = std::thread::scope(|scope| {
        let stop = Stop {
            done: done.clone(),
            wake: &wake,
        };
        let sampler = std::thread::Builder::new()
            .name("arm64-telemetry".into())
            .spawn_scoped(scope, || {
                let mut previous = VcpuSample::default();
                let mut next = Duration::from_secs(1);
                loop {
                    let guard = wake.0.lock().unwrap_or_else(|p| p.into_inner());
                    let (guard, _) = wake
                        .1
                        .wait_timeout_while(guard, next.saturating_sub(start.elapsed()), |_| {
                            !done.load(Ordering::Acquire)
                        })
                        .unwrap_or_else(|p| p.into_inner());
                    let final_sample = done.load(Ordering::Acquire);
                    drop(guard);
                    // Include the last partial second, even for a sub-second run.
                    sample(
                        &mut writer,
                        start.elapsed(),
                        &live.snapshot(),
                        &mut previous,
                    )?;
                    if final_sample {
                        return Ok(());
                    }
                    next = Duration::from_secs(start.elapsed().as_secs() + 1);
                }
            })
            .map_err(err)?;
        let result = execute(live.clone());
        drop(stop);
        combine(
            result,
            sampler
                .join()
                .unwrap_or_else(|_| Err(err("ARM64 telemetry sampler panicked"))),
        )
    })?;
    summary(&mut writer, start.elapsed(), &outcome)?;
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stderr_matches_attribution_parser() {
        let e = ExecutionStats {
            retired: 100,
            tlb_invalidations: 7,
            ..Default::default()
        };
        let j = JitStats {
            compiled_blocks: 2,
            native_retired: 97,
            slow_steps: 3,
            fast_hits: 4,
            fast_misses: 5,
            cache_flushes: 6,
            arena_resets: 1,
            chained_transitions: 8,
            native_entries: 9,
            emitted_code_bytes: 321,
            compile_ns: 1_250_000,
            host_cycles: 901,
            smp_guarded_entries: 2,
            ..Default::default()
        };
        assert_eq!(
            stats_line(e, j, Duration::from_millis(11)),
            "[fyrun] jit_stats guest_insns=100 compiled_blocks=2 fast_tlb_hits=4 fast_tlb_misses=5 slow_steps=3 cache_flushes=6 arena_resets=1 chained_transitions=8 native_entries=9 emitted_code_bytes=321 compile_ms=1.250000 native_retired=97 slow_exits=3 tlb_invalidations=7 host_cycles=901 smp_guarded_entries=2 total_ms=11.000000"
        );
    }

    #[test]
    fn empty_profile_has_explicit_placeholders() {
        assert_eq!(
            profile_line(&ExitProfile::default(), 1_234_567),
            "[fyrun] exit_profile total=0 wfi_ms=1.235 buckets=none top=none truncated=false"
        );
    }

    #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
    #[test]
    fn joined_profile_follows_final_sample() -> Result<()> {
        use fyrun_machine_arm64::{
            Arm64Machine, Arm64MachineConfig, Arm64SmpRunner, SmpEngineKind, platform::RAM_BASE,
        };
        use fyrun_types::{Gpa, GuestMemory};
        let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20))?;
        let cpu = m.initial_cpu_state();
        let words = [0x9ac2_4c26u32, 0x9ac2_4c26, 0x04a0_0000];
        m.memory()
            .write_gpa(Gpa(cpu.pc), &words.map(u32::to_le_bytes).concat())?;
        let mut lines = Vec::new();
        let out = with_sampler(&mut lines, 1, |live| {
            Arm64SmpRunner::new(&m, SmpEngineKind::Jit)
                .with_exit_profiling(true)
                .with_telemetry(Some(live))
                .run(cpu, 3)
        })?;
        let profile = out.exit_profile.ok_or_else(|| err("missing JIT profile"))?;
        assert_eq!(
            profile_line(&profile, out.total_wfi_ns),
            "[fyrun] exit_profile total=3 wfi_ms=0.000 buckets=unsupported_int_ext:2,unsupported_other_opcode:1 top=unsupported_int_ext:0x9ac24c26:2,unsupported_other_opcode:0x04a00000:1 truncated=false"
        );
        let rows = std::str::from_utf8(&lines)
            .map_err(err)?
            .lines()
            .map(serde_json::from_str::<serde_json::Value>)
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(err)?;
        let (last, samples) = rows.split_last().ok_or_else(|| err("empty telemetry"))?;
        assert!(!samples.is_empty() && samples.iter().all(|s| s["event"] == "sample"));
        assert!(last["elapsed_ms"].is_number());
        assert_eq!(
            last,
            &serde_json::json!({
                "event":"summary", "elapsed_ms":last["elapsed_ms"], "total_wfi_ms":0.0,
                "exit_total":3, "exit_truncated":false,
                "exit_buckets":{"unsupported_int_ext":2,"unsupported_other_opcode":1},
                "exit_edges":{"direct_slow":3},
                "atomic_edges":{}, "atomic_modes":{}, "dispatch_bails":{}, "guarded_sources":{},
                "top_slow_opcodes":[
                    {"bucket":"unsupported_int_ext","word":"0x9ac24c26","hits":2},
                    {"bucket":"unsupported_other_opcode","word":"0x04a00000","hits":1}
                ]
            })
        );
        Ok(())
    }

    #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
    #[test]
    fn summary_names_nonzero_diagnostics() -> Result<()> {
        let mut profile = ExitProfile::default();
        for lockfree in [true, false, false] {
            profile.record_attributed(
                ExitReasonBucket::AtomicOrExclusiveFallback,
                Some(0xf822_0023),
                ExitEdge::TlbEligibility,
                DispatchBailReason::None,
                lockfree,
            );
        }
        profile.record_attributed(
            ExitReasonBucket::DispatchNoWordOrFault,
            None,
            ExitEdge::DispatchBail,
            DispatchBailReason::FastNativeLost,
            false,
        );
        profile.guarded_source_counts = [3, 2, 1];
        let mut row = Vec::new();
        summary(
            &mut row,
            Duration::ZERO,
            &SmpRunOutcome {
                vcpus: vec![],
                exec_stats: Default::default(),
                jit_stats: Default::default(),
                total_wfi_ns: 0,
                exit_profile: Some(profile),
            },
        )?;
        let event: serde_json::Value = serde_json::from_slice(&row).map_err(err)?;
        assert_eq!(
            event["exit_edges"],
            serde_json::json!({"tlb_eligibility":3, "dispatch_bail":1})
        );
        assert_eq!(
            event["atomic_edges"],
            serde_json::json!({"tlb_eligibility":3})
        );
        assert_eq!(
            event["atomic_modes"],
            serde_json::json!({"lockfree":1, "guarded":2})
        );
        assert_eq!(
            event["dispatch_bails"],
            serde_json::json!({"fast_native_lost":1})
        );
        assert_eq!(
            event["guarded_sources"],
            serde_json::json!({
                "fast_native_denied":3, "head_excl_rekey":2, "head_excl_second_lookup_hit":1
            })
        );
        Ok(())
    }

    #[test]
    fn jsonl_uses_interval_deltas_and_cumulative_bytes() -> Result<()> {
        let mut lines = Vec::new();
        let mut prev = VcpuSample::default();
        let mut cpus = [VcpuSample::default(); 2];
        cpus[0].retired = 4;
        cpus[0].jit.compiled_blocks = 8;
        cpus[0].jit.emitted_hot_bytes = 60;
        cpus[0].el0_slices = 5;
        sample(&mut lines, Duration::from_secs(1), &cpus, &mut prev)?;
        cpus[1] = VcpuSample {
            retired: 9,
            el0_slices: 1,
            el1_slices: 3,
            wfi_ns: 250_000,
            jit: JitStats {
                compiled_blocks: 3,
                compile_ns: 500_000,
                slow_steps: 2,
                fast_misses: 1,
                native_entries: 7,
                arena_resets: 1,
                emitted_hot_bytes: 40,
                emitted_cold_bytes: 77,
                ..Default::default()
            },
        };
        sample(&mut lines, Duration::from_secs(2), &cpus, &mut prev)?;
        let text = String::from_utf8(lines).map_err(err)?;
        let rows = text
            .lines()
            .map(serde_json::from_str::<serde_json::Value>)
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(err)?;
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[1],
            serde_json::json!({
                "event":"sample",
                "elapsed_s":2.0,"delta_retired":9,"total_retired":13,"delta_compiled_blocks":3,
                "delta_compile_ms":0.5,"delta_slow_steps":2,"delta_fast_hits":0,"delta_fast_misses":1,
                "delta_native_entries":7,"delta_chained_transitions":0,"delta_cache_flushes":0,
                "delta_arena_resets":1,"hot_bytes":100,"cold_bytes":77,"delta_wfi_ms":0.25,
                "el0_ratio":0.25,"vcpu_retired":[4,9]
            })
        );
        Ok(())
    }

    #[test]
    fn joins_on_vm_error_and_propagates_sampler_failure() {
        let mut rows = Vec::new();
        let res = with_sampler(&mut rows, 2, |_| Err(err("guest failed")));
        assert!(res.is_err());
        assert!(rows.ends_with(b"\n"));
        let mut full = [0u8; 0];
        let res = with_sampler(&mut full[..], 1, |_| {
            Ok(SmpRunOutcome {
                vcpus: vec![],
                exec_stats: Default::default(),
                jit_stats: Default::default(),
                total_wfi_ns: 0,
                exit_profile: None,
            })
        });
        assert!(res.is_err());
    }
}
