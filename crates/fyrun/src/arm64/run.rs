//! Cross-platform ARM64 runner integrating `Arm64Machine`, `Arm64SmpRunner`, I/O, and snapshots.
use super::args::{Arm64Args, plan_placement};
use super::control;
use super::io::{SerialSink, ensure_distinct_disks, flush_writable_disks};
pub(super) use super::snapshot::{
    PAGE, combine, load_snapshot, publish_with, save_snapshot, validate_new_target,
};
use super::telemetry;
use crate::shared::cli_args::{AppError, EXIT_OK, EXIT_REBOOT};
use std::fs::File;
use std::io::Write;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use vmm_arm64_exec::platform::{Arm64Machine, Arm64MachineBackends};
use vmm_arm64_exec::{Arm64SmpRunner, CpuState, ExitReason, SmpEngineKind, SmpRunOutcome};
use vmm_contracts::{BlockBackend, Gpa, GuestMemory, VmmError};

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
    machine: &Arc<Arm64Machine>,
    a: &Arm64Args<'_>,
    restored: Option<Vec<CpuState>>,
    deadline: Option<Instant>,
    stop_cause: &Arc<AtomicU8>,
    stop_sent: &Arc<AtomicBool>,
) -> Result<SmpRunOutcome> {
    let trace = a
        .boot
        .trace_el0_svc
        .map(|cap| vmm_arm64_exec::El0Trace::with_watch_pcs(cap, a.boot.watch_pcs.clone()))
        .transpose()?
        .map(Arc::new);
    let done = Arc::new((Mutex::new(false), Condvar::new()));
    let (run_res, wd_res) = std::thread::scope(|scope| {
        let watchdog = deadline.map(|dl| {
            let (wd_m, wd_d) = (Arc::clone(machine), Arc::clone(&done));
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
            telemetry::run(a.telemetry_log, a.cpus, |live| {
                let runner = Arm64SmpRunner::new(machine, a.engine)
                    .with_el0_trace(trace.clone())
                    .with_jit_stats(a.emit_jit_stats)
                    .with_exit_profiling(a.emit_jit_stats || a.telemetry_log.is_some())
                    .with_telemetry(live)
                    .with_slice_budget(a.slice_budget)
                    .with_realtime(a.realtime);
                let start = a.emit_jit_stats.then(Instant::now);
                let outcome = match restored {
                    Some(ref cpus) => runner.run_restored(cpus, a.budget),
                    None => runner.run(machine.initial_cpu_state(), a.budget),
                }?;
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

fn execute(
    mut a: Arm64Args<'_>,
    plan: super::args::Placement,
    library: Option<Arc<vmm_host::HostLibrary>>,
) -> Result<u8> {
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
    ensure_distinct_disks(a.boot.aux.as_ref(), a.virtio_blk.as_ref())?;
    let devices = crate::shared::device_resources::Devices::open(&a.wave, true)?;
    let mut writable_disks: Vec<Arc<dyn BlockBackend>> = Vec::new();
    let mut open_disk = |d: &crate::shared::device_options::Disk<'_>| -> Result<_> {
        let backend = d.open(&a.wave)?;
        if !d.ro {
            writable_disks.push(Arc::clone(&backend));
        }
        Ok(backend)
    };
    let initrd_range = plan.chosen.initrd_range;
    let nvme_disk = a.nvme.as_ref().map(&mut open_disk).transpose()?;
    let virtio_blk_disk = a.virtio_blk.as_ref().map(&mut open_disk).transpose()?;
    let vmapple_aux_disk = a.boot.aux.as_ref().map(open_disk).transpose()?;
    let mut backends = Arm64MachineBackends {
        vmapple_firmware: a.firmware.take(),
        plugin: a.plugin.take().map(|spec| spec.launch()).transpose()?,
        nvme_disk,
        virtio_blk_disk,
        vmapple_aux_disk,
        vmapple_ecid: a.boot.ecid.unwrap_or(u64::from(a.xnu)),
        chosen: plan.chosen,
        tuning_profile: a.profile.take(),
        virtio_gpu_display: a.display,
        ..Default::default()
    };
    devices.attach_arm64(&mut backends, &a.wave)?;
    let window = a.boot.window.requested().then(|| {
        vmm_arm64_exec::platform::gpu_window::NativeWindow::new(
            a.boot.window.fullscreen,
            a.boot.window.hotkey.take(),
            a.control.is_some(),
        )
    });
    let boot_window = library.is_none();
    if let Some(lib) = library {
        let opts = vmm_arm64_exec::platform::NativeArm64GpuOptions {
            connected_displays: 0,
            loads_snapshot: a.load_state.is_some(),
        };
        // SAFETY: --reims-gpu-lib explicitly trusts the pinned native ABI. The
        // launcher pins the module through machine destruction and quiescence.
        backends = unsafe { backends.with_native_gpu_library(lib, opts) }?;
        let gpu = backends
            .native_gpu
            .as_mut()
            .ok_or_else(|| err("missing ARM64 GPU binding"))?;
        gpu.display = a.boot.display;
        gpu.window = window.clone();
    }
    if let Some(cid) = a.vsock_cid {
        backends.vsock = Some(Arc::new(
            vmm_arm64_exec::platform::vsock::StreamBridge::new(cid, a.vsock_socket.take())?,
        ));
    }
    let net = backends.net.clone();
    let mut machine = Arm64Machine::new_with_backends(plan.cfg, backends)?;
    if let Some(window) = &window {
        window.attach(machine.wake().clone());
    }
    if let Some(mac) = a.wave.net_mac {
        crate::shared::device_resources::set_arm_mac(&machine, net, mac)?;
    }
    if let Some(name) = a.wave.console {
        machine
            .devices()
            .virtio_console
            .as_ref()
            .ok_or_else(|| err("missing ARM64 console"))?
            .console_add_port(1, name)?;
    }
    let mut zeros = vec![(machine.fdt_pa(), machine.fdt().len())];
    let mut kernel = plan.kernel;
    if a.xnu {
        kernel = super::args::install_xnu(&mut machine, &a, &plan.image, plan.load_addr)?;
        // The sparse snapshot omits zero pages, including any cleared Mach-O segments.
        if a.load_state.is_some() {
            zeros = vec![(vmm_arm64_exec::platform::RAM_BASE, a.ram_size as usize)];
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
    super::args::install_blobs(&machine, &a, kernel, initrd_range, &mut zeros)?;
    let machine = Arc::new(machine);
    let effective = a.engine.for_machine(&machine);
    if effective != a.engine {
        eprintln!("[fyrun] ARM64 profile caps SIMD at SSE2, using interp");
        a.engine = effective;
    }
    let restored = a
        .load_state
        .map(|p| load_snapshot(&machine, p, &zeros))
        .transpose()?;
    if restored.is_some() {
        if let Some(window) = &window {
            window.after_restore()?;
        }
        // Keep pre-restore TX log separate and free the 64 KiB buffer before streaming.
        let pre = machine.uart().drain_tx()?;
        drop(pre);
    }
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
        a.quiet_serial
            || matches!(
                a.control,
                Some(vmm_core::control::ControlEndpointSpec::Stdio)
            ),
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
    let mut control = match (a.control.take(), &window) {
        (Some(spec), Some(window)) => {
            use vmm_arm64_exec::platform::{Arm64ControlHandler, Arm64ControlServer};
            use vmm_core::control::ControlEndpointSpec;
            use vmm_host::IpcAddress;
            let handler = Arc::new(
                Arm64ControlHandler::new(machine.clone())
                    .with_writable_disks(writable_disks.clone()),
            );
            let events = window.control(handler.clone());
            let server = match spec {
                ControlEndpointSpec::Stdio => Arm64ControlServer::start_stdio(events)?,
                ControlEndpointSpec::NamedPipe(pipe) => {
                    Arm64ControlServer::start(IpcAddress::NamedPipe(pipe), events)?
                }
                ControlEndpointSpec::UnixSocket(path) => {
                    Arm64ControlServer::start(IpcAddress::UnixSocket(path.into()), events)?
                }
            };
            Some((handler, server))
        }
        (spec, _) => control::start(spec, &machine, &writable_disks)?,
    };
    use vmm_arm64_exec::platform::boot_video::{BootWindow, capture_boot_video_ppm};
    let presenter = match &window {
        Some(w) if boot_window => Some(BootWindow::open(machine.clone(), w.clone())?),
        _ => None,
    };
    let mut rx = serial.start_rx(a.boot.rx.take_steps(), Arc::clone(machine.uart()))?;
    machine.uart().set_tx_sink(Some(serial.attach_tx_sink()))?;
    let run_res = run_with_watchdog(&machine, &a, restored, deadline, &stop_cause, &stop_sent);
    let run_res = combine(
        run_res,
        rx.as_mut().map_or(Ok(()), |worker| worker.finish()),
    );
    if let Ok(outcome) = &run_res {
        report_diagnostics(outcome, stop_cause.load(Ordering::Acquire));
    }
    let mut reboot = false;
    let run_res = if let Some((handler, server)) = &mut control {
        let stopped = server.stop();
        reboot = handler.reboot_requested();
        combine(run_res, stopped)
    } else {
        run_res
    };
    let run_res = combine(run_res, presenter.map_or(Ok(()), BootWindow::finish));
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
    let mut states = vec![None; usize::from(a.cpus)];
    for exit in &outcome.vcpus {
        if let Some(slot) = states.get_mut(usize::from(exit.vcpu)) {
            *slot = Some(exit.state.clone());
        }
    }
    let collected: Vec<CpuState> = states
        .into_iter()
        .collect::<Option<_>>()
        .ok_or_else(|| err("missing vCPU state"))?;
    let stop_label = match stop_cause.load(Ordering::Acquire) {
        STOP_EXPECT => "expect",
        STOP_TIMEOUT => "timeout",
        _ if window.as_ref().is_some_and(|w| w.shutdown_requested()) => "window",
        _ => "guest",
    };
    if let Some(p) = a.save_state {
        save_snapshot(&machine, &collected, p)?;
    }
    let (code, summary_reason) = classify_exit(&outcome, a.expect.is_some(), summary.matched)?;
    let (code, summary_reason) = if reboot && a.expect.is_none() {
        (EXIT_REBOOT, ExitReason::SystemReset)
    } else {
        (code, summary_reason)
    };
    eprintln!(
        "[fyrun] ARM64 cpus={} engine={} {summary_reason:?} PL011={} matched={} stop={stop_label}",
        a.cpus,
        engine_name(a.engine),
        summary.count,
        summary.matched,
    );
    Ok(code)
}

pub fn run(a: Arm64Args<'_>) -> std::result::Result<ExitCode, AppError> {
    let plan = plan_placement(&a, PAGE as u64).map_err(|e| AppError::Runtime(e.to_string()))?;
    if a.xnu
        && super::args::is_macho(&plan.image)
        && (a.load_addr.is_some() || a.entry_pc.is_some())
    {
        return Err(AppError::Cli(
            "Mach-O supplies its own segment addresses and entry".into(),
        ));
    }
    crate::shared::native_gpu::launch(a.wave.gpu, "--reims-gpu-lib", |library, _| {
        execute(a, plan, library)
    })
    .map(ExitCode::from)
    .map_err(|e| AppError::Runtime(e.to_string()))
}
