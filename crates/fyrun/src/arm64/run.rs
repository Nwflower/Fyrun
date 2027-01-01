//! ARM64 command policy, host I/O, watchdog, and outcome reporting.
use super::args::{Arm64Args, plan_placement};
use super::io::{SerialSink, flush_writable_disks};
use super::monitor;
use super::select::{SelectedEngine, resolve_runtime};
pub(super) use super::snapshot::{PAGE, combine, publish_with, save_snapshot, validate_new_target};
use super::telemetry;
use crate::shared::cli_args::{AppError, EXIT_OK, EXIT_REBOOT};
use crate::shared::device_resources::ensure_distinct_disks;
use fyrun_machine_arm64::platform::{
    boot_video::capture_boot_video_ppm,
    session::{LaunchOptions, RunOptions, RunningSession, ServiceExit},
};
use fyrun_machine_arm64::{CpuState, ExitReason, SmpEngineKind, SmpRunOutcome};
use fyrun_types::{Gpa, GuestMemory, VmmError};
use std::fs::File;
use std::io::Write;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const STOP_NONE: u8 = 0;
const STOP_EXPECT: u8 = 1;
const STOP_TIMEOUT: u8 = 2;

pub(super) type Result<T> = std::result::Result<T, VmmError>;

pub(super) fn err(msg: impl ToString) -> VmmError {
    VmmError::Device(msg.to_string())
}

fn engine_name(kind: SmpEngineKind) -> &'static str {
    match kind {
        SmpEngineKind::Interpreter => "interp",
        SmpEngineKind::Whp => "whp",
        #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
        SmpEngineKind::Jit => "jit",
    }
}

/// Deterministic, timing-independent exit precedence across all started vCPUs:
/// 1. Fatal/unhandled exit or I/O/host error -> 1
/// 2. `--expect` specified and NOT matched -> 1
/// 3. `--expect` specified and MATCHED -> 0
/// 4. No `--expect` and `SystemReset` on any started vCPU -> 10
/// 5. Clean stop -> 0
fn classify_exit(
    outcome: &SmpRunOutcome,
    expect_set: bool,
    matched: bool,
) -> Result<(u8, ExitReason)> {
    let mut fatal: Option<ExitReason> = None;
    let mut saw_reset = false;
    let mut bsp_reason = ExitReason::Budget;
    for exit in &outcome.vcpus {
        if exit.vcpu == 0 {
            bsp_reason = exit.reason;
        }
        if !exit.started {
            continue;
        }
        match exit.reason {
            ExitReason::Unimplemented(_) | ExitReason::Hvc(_) if fatal.is_none() => {
                fatal = Some(exit.reason);
            }
            ExitReason::SystemReset => saw_reset = true,
            _ => {}
        }
    }
    if let Some(reason) = fatal {
        return Err(err(match reason {
            ExitReason::Unimplemented(insn) => format!("unimplemented ARM64 insn {insn:#010x}"),
            ExitReason::Hvc(imm) => format!("unhandled HVC immediate {imm:#x}"),
            other => format!("fatal ARM64 exit {other:?}"),
        }));
    }
    if expect_set {
        return if matched {
            Ok((EXIT_OK, bsp_reason))
        } else {
            Err(err("expected text absent from PL011"))
        };
    }
    if saw_reset {
        return Ok((EXIT_REBOOT, ExitReason::SystemReset));
    }
    Ok((EXIT_OK, bsp_reason))
}

fn run_with_watchdog(
    session: &mut RunningSession,
    a: &Arm64Args<'_>,
    engine: SmpEngineKind,
    deadline: Option<Instant>,
    stop_cause: &Arc<AtomicU8>,
    stop_sent: &Arc<AtomicBool>,
) -> Result<SmpRunOutcome> {
    let trace = a
        .boot
        .trace_el0_svc
        .map(|cap| fyrun_machine_arm64::El0Trace::with_watch_pcs(cap, a.boot.watch_pcs.clone()))
        .transpose()?
        .map(Arc::new);
    let done = Arc::new((Mutex::new(false), Condvar::new()));
    let (run_res, wd_res) = std::thread::scope(|scope| {
        let watchdog = deadline.map(|dl| {
            let (wd_m, wd_d) = (Arc::clone(session.machine()), Arc::clone(&done));
            let (wd_stop, wd_cause) = (Arc::clone(stop_sent), Arc::clone(stop_cause));
            scope.spawn(move || {
                loop {
                    let guard = wd_d.0.lock().unwrap_or_else(|p| p.into_inner());
                    if *guard {
                        return;
                    }
                    let now = Instant::now();
                    if now >= dl {
                        if wd_stop
                            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                            .is_ok()
                        {
                            wd_cause.store(STOP_TIMEOUT, Ordering::Release);
                        }
                        wd_m.wake().request_stop();
                        let _g = wd_d
                            .1
                            .wait_timeout(guard, Duration::from_millis(5))
                            .unwrap_or_else(|p| p.into_inner())
                            .0;
                    } else {
                        let _g = wd_d
                            .1
                            .wait_timeout(guard, dl - now)
                            .unwrap_or_else(|p| p.into_inner())
                            .0;
                    }
                }
            })
        });
        struct DoneGuard<'a>(&'a (Mutex<bool>, Condvar));
        impl Drop for DoneGuard<'_> {
            fn drop(&mut self) {
                *self.0.0.lock().unwrap_or_else(|p| p.into_inner()) = true;
                self.0.1.notify_all();
            }
        }
        let res = {
            let _guard = DoneGuard(&done);
            telemetry::run(a.telemetry_log, a.config.vcpu_count, |live| {
                let options = RunOptions {
                    engine,
                    trace: trace.clone(),
                    jit_stats: a.emit_jit_stats,
                    exit_profiling: a.emit_jit_stats || a.telemetry_log.is_some(),
                    telemetry: live,
                    per_vcpu_budget: a.budget,
                    slice_budget: a.slice_budget,
                    realtime: a.realtime,
                };
                let start = a.emit_jit_stats.then(Instant::now);
                let outcome = session.run(options)?;
                if let Some(start) = start {
                    telemetry::emit_stats(&outcome, start.elapsed());
                }
                Ok(outcome)
            })
        };
        let wd_res = match watchdog {
            Some(wd) => wd.join().map_err(|_| err("ARM64 watchdog panicked")),
            None => Ok(()),
        };
        (res, wd_res)
    });
    if let Some(trace) = trace {
        let (summary, events) = trace.snapshot();
        eprintln!("[fyrun] EL0 trace {summary}");
        for w in trace.pc_snapshot() {
            eprintln!(
                "[fyrun] PC watch pc={:#x} hits={} last_x0={:#x} last_x8={:#x}",
                w.pc, w.hits, w.last_x0, w.last_x8
            );
        }
        for event in events {
            eprintln!("[fyrun] EL0 {event}");
        }
    }
    combine(run_res, wd_res)
}

fn report_diagnostics(outcome: &SmpRunOutcome, cause: u8) {
    for exit in outcome.vcpus.iter().filter(|e| e.started) {
        let insn = match exit.reason {
            ExitReason::Unimplemented(word) => format!(" insn={word:#010x}"),
            ExitReason::Hvc(_) | ExitReason::Budget => String::new(),
            _ if cause == STOP_TIMEOUT => String::new(),
            _ => continue,
        };
        let cpu = &exit.state;
        let sys = &cpu.sys;
        eprintln!(
            "[fyrun] ARM64 diag vcpu={} pc={:#x} el={} esr={:#x} far={:#x} vbar={:#x} sctlr={:#x} ttbr0={:#x} elr={:#x}{insn}",
            exit.vcpu,
            cpu.pc,
            cpu.pstate.el,
            sys.esr_el1,
            sys.far_el1,
            sys.vbar_el1,
            sys.sctlr_el1,
            sys.ttbr0_el1,
            sys.elr_el1,
        );
    }
}

pub(super) fn validate_outputs_and_disks(a: &Arm64Args<'_>) -> Result<()> {
    for (lbl, p) in [
        ("boot framebuffer", a.boot.ppm),
        ("snapshot", a.save_state),
        ("DTB output", a.dtb_out),
        ("serial log", a.serial_log),
        ("telemetry log", a.telemetry_log),
    ] {
        if let Some(target) = p {
            validate_new_target(lbl, target)?;
        }
    }
    ensure_distinct_disks(a.nvme.as_ref(), a.virtio_blk.as_ref())?;
    ensure_distinct_disks(a.boot.aux.as_ref(), a.nvme.as_ref())?;
    ensure_distinct_disks(a.boot.aux.as_ref(), a.virtio_blk.as_ref())
}

fn validate_smp_engine(
    engine: &mut SmpEngineKind,
    requested: &'static str,
    machine: &fyrun_machine_arm64::Arm64Machine,
) -> Result<()> {
    let effective = engine.for_machine(machine);
    if effective != *engine {
        if requested != "auto" {
            return Err(VmmError::InvalidConfig(format!(
                "ARM64 requested_engine={requested} actual_engine=none: SSE2 profile on AVX2 host requires --engine interp"
            )));
        }
        eprintln!("[fyrun] ARM64 automatic selection: SSE2 profile on AVX2 host requires interp");
        *engine = effective;
    }
    effective.validate(machine)
}

fn report_whp(outcome: &SmpRunOutcome, whp_reported: &mut bool) {
    if let Some(stats) = outcome.vcpus.first().and_then(|v| v.whp) {
        *whp_reported = true;
        let j = outcome.jit_stats;
        eprintln!(
            "[fyrun] ARM64 actual_engine=whp partition=created blocks={} hardware_retired={} slow_steps={} refills={} loads={} stores={} slow_instruction={} slow_memory={} slow_fetch={} interrupts={} guest_retired={} hardware_pct={:.2}",
            j.native_entries,
            j.native_retired,
            j.slow_steps,
            stats.refills,
            stats.loads,
            stats.stores,
            stats.slow_instruction,
            stats.slow_memory,
            stats.slow_fetch,
            stats.interrupts,
            outcome.exec_stats.retired,
            100.0 * j.native_retired as f64 / outcome.exec_stats.retired as f64,
        );
    }
}

fn collect_states(outcome: &SmpRunOutcome, cpus: u16) -> Result<Vec<CpuState>> {
    let mut states = vec![None; usize::from(cpus)];
    for exit in &outcome.vcpus {
        if let Some(slot) = states.get_mut(usize::from(exit.vcpu)) {
            *slot = Some(exit.state.clone());
        }
    }
    states
        .into_iter()
        .collect::<Option<_>>()
        .ok_or_else(|| err("missing vCPU state"))
}

fn execute(
    mut a: Arm64Args<'_>,
    mut engine: SmpEngineKind,
    requested: &'static str,
    reason: &'static str,
    plan: super::args::Placement,
    library: Option<Arc<fyrun_host::HostLibrary>>,
    whp_reported: &mut bool,
) -> Result<u8> {
    validate_outputs_and_disks(&a)?;
    let initrd_range = plan.chosen.initrd_range;
    let mut writable_disks = Vec::new();
    let (backends, forwards) =
        super::devices::prepare_backends(&mut a, plan.chosen, library, &mut writable_disks)?;
    let stdio_control = matches!(
        a.control,
        Some(fyrun_control::protocol::ControlEndpointSpec::Stdio)
    );
    let launch = LaunchOptions {
        control: a.control.take(),
        forwards,
        window: a.boot.take_window(),
        native_display: a.boot.display,
        vsock: a.vsock_cid.map(|cid| (cid, a.vsock_socket.take())),
        console_port: a.devices.console.map(str::to_owned),
        disable_snapshots: false,
    };
    let mut zeros = Vec::new();
    let session = launch.prepare(plan.cfg, backends, |machine| {
        zeros.push((machine.fdt_pa(), machine.fdt().len()));
        let mut kernel = plan.kernel;
        if a.xnu {
            kernel = super::args::install_xnu(machine, &a, &plan.image, plan.load_addr)?;
            // The sparse snapshot omits zero pages, including any cleared Mach-O segments.
            if a.load_state.is_some() {
                zeros = vec![(
                    fyrun_machine_arm64::platform::RAM_BASE,
                    a.config.platform.ram_size as usize,
                )];
            }
        } else if !plan.image.is_empty() {
            if machine.fdt().len() != plan.fdt_len {
                return Err(err("generated FDT length changed unexpectedly"));
            }
            machine
                .memory()
                .write_gpa(Gpa(plan.load_addr), &plan.image)?;
            zeros.push((plan.load_addr, plan.image.len()));
            if let Some((start, ref bytes)) = plan.initrd {
                machine.memory().write_gpa(Gpa(start), bytes)?;
                zeros.push((start, bytes.len()));
            }
        }
        super::args::install_blobs(machine, &a, kernel, initrd_range, &mut zeros)
    })?;
    let machine = Arc::clone(session.machine());
    validate_smp_engine(&mut engine, requested, &machine)?;
    let session = match a.load_state {
        Some(path) => session.restore(path, &zeros)?,
        None => session,
    };
    if let Some(p) = a.dtb_out {
        publish_with(p, "dtb", |out| out.write_all(machine.fdt()).map_err(err))?;
    }
    let stop_cause = Arc::new(AtomicU8::new(STOP_NONE));
    let stop_sent = Arc::new(AtomicBool::new(false));
    let (match_cause, match_sent) = (Arc::clone(&stop_cause), Arc::clone(&stop_sent));
    let log = a
        .serial_log
        .map(File::create_new)
        .transpose()
        .map_err(err)?;
    let serial = Arc::new(SerialSink::new(
        log,
        a.quiet_serial || stdio_control,
        a.expect,
        Arc::clone(machine.wake()),
        move || {
            if match_sent
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                match_cause.store(STOP_EXPECT, Ordering::Release);
            }
        },
    )?);
    let deadline = a
        .timeout
        .map(|d| {
            Instant::now()
                .checked_add(d)
                .ok_or_else(|| err("--timeout-secs overflows host clock"))
        })
        .transpose()?;
    let mut session = session.start(&writable_disks)?;
    let run_res = (|| {
        let mut rx = serial.start_rx(a.boot.rx.take_steps(), Arc::clone(machine.uart()))?;
        machine.uart().set_tx_sink(Some(serial.attach_tx_sink()))?;
        let run_res =
            run_with_watchdog(&mut session, &a, engine, deadline, &stop_cause, &stop_sent);
        combine(
            run_res,
            rx.as_mut().map_or(Ok(()), |worker| worker.finish()),
        )
    })();
    if let Ok(outcome) = &run_res {
        report_whp(outcome, whp_reported);
        report_diagnostics(outcome, stop_cause.load(Ordering::Acquire));
    }
    eprintln!(
        "[fyrun] ARM64 requested_engine={requested} selected_engine={} reason=\"{reason}\" simd_cap={:?} restore={}",
        engine_name(engine),
        machine.host_simd_cap(),
        a.load_state.is_some()
    );
    let mut exit = ServiceExit::default();
    let run_res = combine(run_res, session.finish().map(|result| exit = result));
    let run_res = combine(
        run_res,
        a.boot.ppm.map_or(Ok(()), |path| {
            publish_with(path, "ppm", |out| {
                capture_boot_video_ppm(machine.memory().as_ref(), machine.boot_video()?, out)
            })
        }),
    );
    let detach_res = machine.uart().set_tx_sink(None);
    let serial = Arc::try_unwrap(serial).map_err(|_| err("PL011 TX sink still retained"))?;
    let (summary, io_res) = serial.finish(deadline)?;
    let flush_res = flush_writable_disks(&writable_disks);
    let outcome = combine(combine(combine(run_res, detach_res), io_res), flush_res)?;
    let collected = collect_states(&outcome, a.config.vcpu_count)?;
    let stop_label = match stop_cause.load(Ordering::Acquire) {
        STOP_EXPECT => "expect",
        STOP_TIMEOUT => "timeout",
        _ if exit.window_closed => "window",
        _ => "guest",
    };
    if let Some(p) = a.save_state {
        save_snapshot(&machine, &collected, p)?;
    }
    if let Some(path) = a.boot.screenshot {
        let frame = machine.gpu_display(0)?;
        if !frame.active {
            return Err(err("--screenshot-out: inactive scanout 0"));
        }
        let png = frame.encode_png()?;
        publish_with(path, "png", |out| out.write_all(&png).map_err(err))?;
    }
    let (code, summary_reason) = classify_exit(&outcome, a.expect.is_some(), summary.matched)?;
    let (code, summary_reason) = if exit.reboot && a.expect.is_none() {
        (EXIT_REBOOT, ExitReason::SystemReset)
    } else {
        (code, summary_reason)
    };
    eprintln!(
        "[fyrun] ARM64 cpus={} engine={} {summary_reason:?} PL011={} matched={} stop={stop_label}",
        a.config.vcpu_count,
        engine_name(engine),
        summary.count,
        summary.matched,
    );
    Ok(code)
}

pub fn run(a: Arm64Args<'_>) -> std::result::Result<ExitCode, AppError> {
    let requested = a.engine.label();
    let (smp_engine, reason) = {
        let (selected, opened, reason) = resolve_runtime(&a)?;
        match selected {
            SelectedEngine::Monitor => {
                let opened = opened.ok_or_else(|| {
                    AppError::Runtime("monitor selected without an opened monitor image".into())
                })?;
                return monitor::run(a, opened, requested, reason);
            }
            SelectedEngine::Smp(engine) => (engine, reason),
        }
    };
    run_smp(a, smp_engine, requested, reason)
}

fn run_smp(
    a: Arm64Args<'_>,
    engine: SmpEngineKind,
    requested: &'static str,
    reason: &'static str,
) -> std::result::Result<ExitCode, AppError> {
    let whp = engine == SmpEngineKind::Whp;
    let restore = a.load_state.is_some();
    if whp {
        eprintln!(
            "[fyrun] ARM64 requested_engine=whp whp_target={} restore={restore}",
            cfg!(all(windows, target_arch = "x86_64"))
        );
    }
    let mut whp_reported = false;
    let plan =
        plan_placement(&a, PAGE as u64, false).map_err(|e| AppError::Runtime(e.to_string()))?;
    if a.xnu
        && super::args::is_macho(&plan.image)
        && (a.load_addr.is_some() || a.entry_pc.is_some())
    {
        return Err(AppError::Cli(
            "Mach-O supplies its own segment addresses and entry".into(),
        ));
    }
    let result = crate::shared::native_gpu::launch(a.devices.gpu, "--reims-gpu-lib", |lib, _| {
        execute(a, engine, requested, reason, plan, lib, &mut whp_reported)
    })
    .map(ExitCode::from)
    .map_err(|e| AppError::Runtime(e.to_string()));
    if whp
        && !whp_reported
        && let Err(err) = &result
    {
        eprintln!(
            "[fyrun] ARM64 requested_engine=whp actual_engine=none restore={restore} failed={err:?}"
        );
    }
    result
}
