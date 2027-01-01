//! Rootstock Monitor execution path for `fyrun arm64` (Windows x86-64, `feature = "rootstock"`).

#[cfg(all(windows, target_arch = "x86_64", feature = "rootstock"))]
mod imp {
    use super::super::args::{Arm64Args, plan_placement};
    use super::super::io::{SerialSink, flush_writable_disks};
    use super::super::run::{err, validate_outputs_and_disks};
    use super::super::select::{MonitorProbe, candidate_monitor_paths};
    use super::super::snapshot::{PAGE, combine, publish_with};
    use crate::shared::cli_args::{AppError, EXIT_OK, EXIT_REBOOT};
    use fyrun_machine_arm64::platform::{
        Arm64MachineProfile, RAM_BASE,
        session::{LaunchOptions, ServiceExit},
    };
    use fyrun_rootstock::{Monitor, Outcome, RunOptions};
    use fyrun_types::{Gpa, GuestMemory, VmmError};
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::process::ExitCode;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
    use std::time::Instant;

    const STOP_NONE: u8 = 0;
    const STOP_EXPECT: u8 = 1;
    const GIB: u64 = 1 << 30;
    const MIN_LOW_MEM: u64 = 1024 << 20;
    const MAX_LOW_MEM: u64 = 4064 << 20;
    const LOW_MEM_ALIGN: u64 = 2 << 20;

    /// Unstripped binary marker detected by `tools/release/package_runtime.py` to enforce
    /// mixed-license (`AGPL-3.0-only AND GPL-3.0-only`) declaration on packages built with `rootstock`.
    #[used]
    static MIXED_LICENSE_MARKER: &[u8] = b"FYRUN_LICENSE_COMPONENT=fyrun-rootstock:GPL-3.0-only\0";

    pub(crate) struct OpenedMonitor {
        monitor: Monitor,
        path: PathBuf,
    }

    pub(crate) fn probe_monitor(
        explicit: Option<&Path>,
    ) -> (MonitorProbe, Option<OpenedMonitor>, Option<String>) {
        // Keep the mixed-license marker referenced across LTO / linker GC.
        let _ = std::hint::black_box(MIXED_LICENSE_MARKER);
        if let Some(path) = explicit {
            if !path.exists() {
                return (
                    MonitorProbe::ImageMissing,
                    None,
                    Some(format!("{}: not found", path.display())),
                );
            }
            return match Monitor::open(path) {
                Ok(monitor) => (
                    MonitorProbe::Ready,
                    Some(OpenedMonitor {
                        monitor,
                        path: path.to_path_buf(),
                    }),
                    None,
                ),
                Err(VmmError::HypervisorUnavailable(msg)) => {
                    (MonitorProbe::WhpUnavailable, None, Some(msg))
                }
                Err(e) => (MonitorProbe::ImageInvalid, None, Some(e.to_string())),
            };
        }

        let Ok(exe) = std::env::current_exe() else {
            return (
                MonitorProbe::ImageMissing,
                None,
                Some("unable to locate running executable".into()),
            );
        };
        let mut saw_existing = false;
        let mut last_err = None;
        for candidate in candidate_monitor_paths(&exe) {
            if !candidate.is_file() {
                continue;
            }
            saw_existing = true;
            match Monitor::open(&candidate) {
                Ok(monitor) => {
                    return (
                        MonitorProbe::Ready,
                        Some(OpenedMonitor {
                            monitor,
                            path: candidate,
                        }),
                        None,
                    );
                }
                Err(VmmError::HypervisorUnavailable(msg)) => {
                    return (MonitorProbe::WhpUnavailable, None, Some(msg));
                }
                Err(e) => {
                    last_err = Some(format!("{}: {e}", candidate.display()));
                }
            }
        }
        if saw_existing {
            (MonitorProbe::ImageInvalid, None, last_err)
        } else {
            (
                MonitorProbe::ImageMissing,
                None,
                Some("no rootstock.bin in ../share or beside executable".into()),
            )
        }
    }

    fn trim_pool_for_pa_limit(a: &mut Arm64Args<'_>, pa_limit: u64) -> Result<(), VmmError> {
        let ram_end = RAM_BASE
            .checked_add(a.config.platform.ram_size)
            .ok_or_else(|| VmmError::InvalidConfig("guest RAM range overflow".into()))?;
        if ram_end > pa_limit {
            return Err(VmmError::InvalidConfig(format!(
                "guest RAM end {ram_end:#x} exceeds monitor host PA limit {pa_limit:#x}"
            )));
        }
        if a.config.profile == Arm64MachineProfile::Vmapple {
            let base = a.config.platform.pool_room_base.0;
            let avail = if base >= pa_limit {
                0
            } else {
                (pa_limit - base) & !(GIB - 1)
            };
            if a.explicit_pool && a.config.platform.pool_room_size > avail {
                return Err(VmmError::InvalidConfig(format!(
                    "--pool-mib exceeds monitor host PA limit ({} GiB available)",
                    avail >> 30
                )));
            }
            a.config.platform.pool_room_size = a.config.platform.pool_room_size.min(avail);
        } else if a
            .config
            .platform
            .pool_room_base
            .0
            .checked_add(a.config.platform.pool_room_size)
            .is_none_or(|end| end > pa_limit)
        {
            return Err(VmmError::InvalidConfig(format!(
                "GPU pool exceeds monitor host PA limit {pa_limit:#x}"
            )));
        }
        Ok(())
    }

    pub(crate) fn run(
        mut a: Arm64Args<'_>,
        opened: OpenedMonitor,
        requested: &'static str,
        reason: &'static str,
    ) -> Result<ExitCode, AppError> {
        eprintln!(
            "[fyrun] ARM64 requested_engine={requested} selected_engine=monitor reason=\"{reason}\" monitor={}",
            opened.path.display()
        );
        trim_pool_for_pa_limit(&mut a, opened.monitor.pa_limit())
            .map_err(|e| AppError::Runtime(e.to_string()))?;
        let plan =
            plan_placement(&a, PAGE as u64, true).map_err(|e| AppError::Runtime(e.to_string()))?;
        validate_outputs_and_disks(&a).map_err(|e| AppError::Runtime(e.to_string()))?;

        crate::shared::native_gpu::launch(a.devices.gpu, "--reims-gpu-lib", |library, quiesced| {
            execute_monitor(a, plan, opened, library, quiesced)
        })
        .map(ExitCode::from)
        .map_err(|e| match e {
            VmmError::HypervisorUnavailable(msg) => AppError::WhpUnavailable(msg),
            other => AppError::Runtime(other.to_string()),
        })
    }

    fn execute_monitor(
        mut a: Arm64Args<'_>,
        plan: super::super::args::Placement,
        opened: OpenedMonitor,
        library: Option<Arc<fyrun_host::HostLibrary>>,
        quiesced: &mut Option<bool>,
    ) -> Result<u8, VmmError> {
        let deadline = a
            .timeout
            .map(|d| {
                Instant::now()
                    .checked_add(d)
                    .ok_or_else(|| err("--timeout-secs overflows host clock"))
            })
            .transpose()?;
        let low_memory_bytes =
            a.config.platform.ram_size.clamp(MIN_LOW_MEM, MAX_LOW_MEM) & !(LOW_MEM_ALIGN - 1);
        let stdio_control = matches!(
            a.control,
            Some(fyrun_control::protocol::ControlEndpointSpec::Stdio)
        );
        let firmware_copy = a.firmware.clone();
        let control_copy = a.control.clone();
        let window_copy = a.boot.take_window();
        let vsock_socket_copy = a.vsock_socket.clone();
        let rx_steps_copy = a.boot.rx.take_steps();
        let mut dtb_written = false;
        let mut serial_created = false;

        for wide in [false, true] {
            a.firmware = firmware_copy.clone();
            let mut writable_disks = Vec::new();
            let (mut backends, forwards) = super::super::devices::prepare_backends(
                &mut a,
                plan.chosen.clone(),
                library.clone(),
                &mut writable_disks,
            )?;
            backends.vmapple_cfg_memory = a.config.profile == Arm64MachineProfile::Vmapple;
            let launch = LaunchOptions {
                control: control_copy.clone(),
                forwards,
                window: window_copy.clone(),
                native_display: a.boot.display,
                vsock: a.vsock_cid.map(|cid| (cid, vsock_socket_copy.clone())),
                console_port: a.devices.console.map(str::to_owned),
                disable_snapshots: true,
            };
            let mut zeros = Vec::new();
            let initrd_range = plan.chosen.initrd_range;
            let prepared = launch.prepare(plan.cfg.clone(), backends, |machine| {
                zeros.push((machine.fdt_pa(), machine.fdt().len()));
                if !plan.image.is_empty() {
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
                super::super::args::install_blobs(
                    machine,
                    &a,
                    plan.kernel.clone(),
                    initrd_range,
                    &mut zeros,
                )
            })?;
            if let Some(p) = a.dtb_out
                && !dtb_written
            {
                publish_with(p, "dtb", |out| {
                    out.write_all(prepared.machine().fdt()).map_err(err)
                })?;
                dtb_written = true;
            }
            let session = prepared.start(&writable_disks)?;
            let machine = Arc::clone(session.machine());
            let weak_machine = Arc::downgrade(&machine);

            let stop = Arc::new(AtomicBool::new(false));
            let stop_cause = Arc::new(AtomicU8::new(STOP_NONE));
            let match_stop = Arc::clone(&stop);
            let match_cause = Arc::clone(&stop_cause);
            let log = match a.serial_log {
                Some(path) if !serial_created => {
                    let f = File::create_new(path).map_err(err)?;
                    serial_created = true;
                    Some(f)
                }
                Some(path) => Some(OpenOptions::new().append(true).open(path).map_err(err)?),
                None => None,
            };
            let serial = Arc::new(SerialSink::new(
                log,
                a.quiet_serial || stdio_control,
                a.expect,
                Arc::clone(machine.wake()),
                move || {
                    match_cause.store(STOP_EXPECT, Ordering::Release);
                    match_stop.store(true, Ordering::Release);
                },
            )?);

            let entry_pc = machine.config().entry_pc;
            let x0 = if machine.vmapple().is_some() {
                0
            } else {
                machine.fdt_pa()
            };
            let (run_res, rx_res) = {
                let mut rx = serial.start_rx(rx_steps_copy.clone(), Arc::clone(machine.uart()))?;
                machine.uart().set_tx_sink(Some(serial.attach_tx_sink()))?;
                let run_res = opened.monitor.run(
                    Arc::clone(&machine),
                    RunOptions {
                        entry_pc,
                        x0,
                        low_memory_bytes,
                        wide,
                        deadline,
                        stop: Arc::clone(&stop),
                    },
                );
                let rx_res = rx.as_mut().map_or(Ok(()), |w| w.finish());
                (run_res, rx_res)
            };
            let detach_res = machine.uart().set_tx_sink(None);
            let (summary, io_res) = Arc::try_unwrap(serial)
                .map_err(|_| err("PL011 TX sink still retained"))?
                .finish(deadline)?;
            let mut service_exit = ServiceExit::default();
            let service_res = session.finish().map(|res| service_exit = res);

            // Wide-address retry: release the old partition, GPU, machine, and disk handles
            // completely before rebuilding at most once.
            if matches!(run_res, Ok(Outcome::WiderAddress))
                && !wide
                && rx_res.is_ok()
                && detach_res.is_ok()
                && io_res.is_ok()
                && service_res.is_ok()
            {
                let close_res = machine.devices().gpu.transport().close();
                if close_res.is_err() && a.devices.gpu.is_some() {
                    *quiesced = Some(false);
                }
                drop(machine);
                drop(writable_disks);
                close_res?;
                if weak_machine.upgrade().is_some() {
                    return Err(err("old machine retained before wide-address rebuild"));
                }
                eprintln!("[fyrun] ARM64 engine=monitor retrying in wide-address mode");
                continue;
            }

            let expect_res = if a.expect.is_some() && !summary.matched {
                Err(err("expected text absent from PL011"))
            } else {
                Ok(())
            };
            // Capture screenshot before closing the GPU, only when the run itself succeeded.
            let shot_res = if let Some(path) = a.boot.screenshot
                && run_res.is_ok()
                && expect_res.is_ok()
            {
                match machine.gpu_display(0) {
                    Ok(frame) if frame.active => match frame.encode_png() {
                        Ok(png) => {
                            publish_with(path, "png", |out| out.write_all(&png).map_err(err))
                        }
                        Err(e) => Err(e),
                    },
                    Ok(_) => Err(err("--screenshot-out: inactive scanout 0")),
                    Err(e) => Err(e),
                }
            } else {
                Ok(())
            };

            // Required teardown check order: disk flush -> explicit GPU close -> drop machine -> quiesce.
            let flush_disks_res = flush_writable_disks(&writable_disks);
            let flush_avp_res = machine.vmapple().map_or(Ok(()), |avp| avp.flush_storage());
            let gpu = machine.devices().gpu.transport();
            let gpu_close_res = gpu.close();
            let gpu_fault_res = gpu.fault().map_or(Ok(()), Err);
            if gpu_close_res.is_err() && a.devices.gpu.is_some() {
                // Failed retirement may leave a live backend; skip process-final quiesce ABI.
                *quiesced = Some(false);
            }

            drop(machine);
            drop(writable_disks);
            let leaked_res = if weak_machine.upgrade().is_some() {
                Err(err("Arm64Machine retained after monitor teardown"))
            } else {
                Ok(())
            };

            let outcome = combine(
                combine(
                    combine(
                        combine(
                            combine(
                                combine(
                                    combine(
                                        combine(
                                            combine(combine(run_res, rx_res), detach_res),
                                            io_res,
                                        ),
                                        service_res,
                                    ),
                                    flush_disks_res,
                                ),
                                flush_avp_res,
                            ),
                            gpu_close_res,
                        ),
                        gpu_fault_res,
                    ),
                    leaked_res,
                ),
                combine(expect_res, shot_res),
            )?;

            let code = if a.expect.is_some() {
                EXIT_OK
            } else if outcome == Outcome::Reset || service_exit.reboot {
                EXIT_REBOOT
            } else {
                EXIT_OK
            };
            let stop_label = if stop_cause.load(Ordering::Acquire) == STOP_EXPECT {
                "expect"
            } else if service_exit.window_closed {
                "window"
            } else if outcome == Outcome::Stopped && deadline.is_some_and(|dl| Instant::now() >= dl)
            {
                "timeout"
            } else {
                "guest"
            };
            eprintln!(
                "[fyrun] ARM64 cpus={} engine=monitor {outcome:?} PL011={} matched={} stop={stop_label}",
                a.config.vcpu_count, summary.count, summary.matched,
            );
            return Ok(code);
        }

        Err(err("monitor wide-address retry limit exceeded"))
    }
}

#[cfg(not(all(windows, target_arch = "x86_64", feature = "rootstock")))]
mod imp {
    use super::super::args::Arm64Args;
    use super::super::select::MonitorProbe;
    use crate::shared::cli_args::AppError;
    use std::path::Path;
    use std::process::ExitCode;

    pub(crate) struct OpenedMonitor;

    pub(crate) fn probe_monitor(
        _explicit: Option<&Path>,
    ) -> (MonitorProbe, Option<OpenedMonitor>, Option<String>) {
        if !cfg!(feature = "rootstock") {
            (
                MonitorProbe::FeatureDisabled,
                None,
                Some("Cargo feature 'rootstock' is disabled".into()),
            )
        } else {
            (
                MonitorProbe::UnsupportedPlatform,
                None,
                Some("Rootstock Monitor backend requires Windows x86-64".into()),
            )
        }
    }

    pub(crate) fn run(
        _a: Arm64Args<'_>,
        _opened: OpenedMonitor,
        _requested: &'static str,
        _reason: &'static str,
    ) -> Result<ExitCode, AppError> {
        Err(AppError::Cli(
            "--engine monitor requires Windows x86-64 with Cargo feature 'rootstock'".into(),
        ))
    }
}

pub(crate) use imp::{OpenedMonitor, probe_monitor, run};
