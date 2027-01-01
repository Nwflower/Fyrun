//! Rootstock Monitor execution path for `fyrun arm64` (Windows x86-64, `feature = "rootstock"`).

#[cfg(all(windows, target_arch = "x86_64", feature = "rootstock"))]
mod imp {
    use super::super::args::{Arm64Args, Placement, plan_placement};
    use super::super::io::flush_writable_disks;
    use super::super::lifecycle::{
        capture_screenshot, compute_deadline, create_serial_sink, display_real_path,
        is_stdio_control, prepare_session, verify_manifest_digest, write_dtb_if_requested,
    };
    use super::super::run::{err, validate_outputs_and_disks};
    use super::super::select::{MonitorProbe, candidate_monitor_paths};
    use super::super::snapshot::{PAGE, combine};
    use crate::shared::cli_args::{AppError, EXIT_OK, EXIT_REBOOT};
    use fyrun_machine_arm64::platform::{Arm64MachineProfile, RAM_BASE, session::ServiceExit};
    use fyrun_rootstock::{Monitor, Outcome, RunOptions};
    use fyrun_types::VmmError;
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

    fn open_verified(
        exe: Option<&Path>,
        path: &Path,
    ) -> (MonitorProbe, Option<OpenedMonitor>, Option<String>) {
        let real_path = display_real_path(path);
        if let Err(msg) = verify_manifest_digest(exe, &real_path) {
            return (MonitorProbe::ImageInvalid, None, Some(msg));
        }
        match Monitor::open(&real_path) {
            Ok(monitor) => (
                MonitorProbe::Ready,
                Some(OpenedMonitor {
                    monitor,
                    path: real_path,
                }),
                None,
            ),
            Err(VmmError::HypervisorUnavailable(msg)) => {
                (MonitorProbe::WhpUnavailable, None, Some(msg))
            }
            Err(e) => (MonitorProbe::ImageInvalid, None, Some(e.to_string())),
        }
    }

    pub(crate) fn probe_monitor(
        explicit: Option<&Path>,
    ) -> (MonitorProbe, Option<OpenedMonitor>, Option<String>) {
        // Keep the mixed-license marker referenced across LTO / linker GC.
        let _ = std::hint::black_box(MIXED_LICENSE_MARKER);
        let exe = std::env::current_exe().ok();
        if let Some(path) = explicit {
            if !path.exists() {
                return (
                    MonitorProbe::ImageMissing,
                    None,
                    Some(format!("{}: not found", path.display())),
                );
            }
            return open_verified(exe.as_deref(), path);
        }

        let Some(exe_path) = exe else {
            return (
                MonitorProbe::ImageMissing,
                None,
                Some("unable to locate running executable".into()),
            );
        };
        let mut saw_existing = false;
        let mut last_err = None;
        for candidate in candidate_monitor_paths(&exe_path) {
            if !candidate.is_file() {
                continue;
            }
            saw_existing = true;
            let (probe, opened, detail) = open_verified(Some(&exe_path), &candidate);
            if probe == MonitorProbe::Ready || probe == MonitorProbe::WhpUnavailable {
                return (probe, opened, detail);
            }
            last_err = detail.map(|msg| format!("{}: {msg}", candidate.display()));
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

    /// Maps a completed monitor outcome to a final result, rejecting mid-run wide transitions
    /// instead of cold-rebuilding the machine or republishing control readiness.
    fn reject_unexpected_wider(outcome: Outcome) -> Result<Outcome, VmmError> {
        if outcome == Outcome::WiderAddress {
            Err(err(
                "monitor requested wide-address transition mid-run; live partition/state handoff is not supported",
            ))
        } else {
            Ok(outcome)
        }
    }

    pub(crate) fn run(
        mut a: Arm64Args<'_>,
        opened: OpenedMonitor,
        requested: &'static str,
        reason: &'static str,
    ) -> Result<ExitCode, AppError> {
        let wide = a.config.profile == Arm64MachineProfile::LinuxVirt;
        eprintln!(
            "[fyrun] ARM64 requested_engine={requested} selected_engine=monitor reason=\"{reason}\" wide={wide} monitor={}",
            opened.path.display()
        );
        trim_pool_for_pa_limit(&mut a, opened.monitor.pa_limit())
            .map_err(|e| AppError::Runtime(e.to_string()))?;
        let plan =
            plan_placement(&a, PAGE as u64, true).map_err(|e| AppError::Runtime(e.to_string()))?;
        validate_outputs_and_disks(&a).map_err(|e| AppError::Runtime(e.to_string()))?;

        crate::shared::native_gpu::launch(a.devices.gpu, "--reims-gpu-lib", |library, quiesced| {
            execute_monitor(a, plan, opened, wide, library, quiesced)
        })
        .map(ExitCode::from)
        .map_err(|e| match e {
            VmmError::HypervisorUnavailable(msg) => AppError::WhpUnavailable(msg),
            other => AppError::Runtime(other.to_string()),
        })
    }

    fn execute_monitor(
        mut a: Arm64Args<'_>,
        plan: Placement,
        opened: OpenedMonitor,
        wide: bool,
        library: Option<Arc<fyrun_host::HostLibrary>>,
        quiesced: &mut Option<bool>,
    ) -> Result<u8, VmmError> {
        let deadline = compute_deadline(&a)?;
        let low_memory_bytes =
            a.config.platform.ram_size.clamp(MIN_LOW_MEM, MAX_LOW_MEM) & !(LOW_MEM_ALIGN - 1);
        let stdio_control = is_stdio_control(&a);

        let prepared = prepare_session(&mut a, plan, library, true)?;
        let writable_disks = prepared.writable_disks;
        write_dtb_if_requested(&a, prepared.session.machine())?;

        let session = prepared.session.start(&writable_disks)?;
        let machine = Arc::clone(session.machine());
        let weak_machine = Arc::downgrade(&machine);

        let stop = Arc::new(AtomicBool::new(false));
        let stop_cause = Arc::new(AtomicU8::new(STOP_NONE));
        let match_stop = Arc::clone(&stop);
        let match_cause = Arc::clone(&stop_cause);
        let serial = create_serial_sink(&a, stdio_control, &machine, move || {
            match_cause.store(STOP_EXPECT, Ordering::Release);
            match_stop.store(true, Ordering::Release);
        })?;

        let entry_pc = machine.config().entry_pc;
        let x0 = if machine.vmapple().is_some() {
            0
        } else {
            machine.fdt_pa()
        };
        let (run_res, rx_res) = {
            let mut rx = serial.start_rx(a.boot.rx.take_steps(), Arc::clone(machine.uart()))?;
            machine.uart().set_tx_sink(Some(serial.attach_tx_sink()))?;
            let run_res = opened
                .monitor
                .run(
                    Arc::clone(&machine),
                    RunOptions {
                        entry_pc,
                        x0,
                        low_memory_bytes,
                        wide,
                        deadline,
                        stop: Arc::clone(&stop),
                    },
                )
                .and_then(reject_unexpected_wider);
            let rx_res = rx.as_mut().map_or(Ok(()), |w| w.finish());
            (run_res, rx_res)
        };
        let detach_res = machine.uart().set_tx_sink(None);
        let (summary, io_res) = Arc::try_unwrap(serial)
            .map_err(|_| err("PL011 TX sink still retained"))?
            .finish(deadline)?;
        let mut service_exit = ServiceExit::default();
        let service_res = session.finish().map(|res| service_exit = res);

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
            capture_screenshot(&machine, path)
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
                                    combine(combine(combine(run_res, rx_res), detach_res), io_res),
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
        } else if outcome == Outcome::Stopped && deadline.is_some_and(|dl| Instant::now() >= dl) {
            "timeout"
        } else {
            "guest"
        };
        eprintln!(
            "[fyrun] ARM64 cpus={} engine=monitor {outcome:?} PL011={} matched={} stop={stop_label}",
            a.config.vcpu_count, summary.count, summary.matched,
        );
        Ok(code)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn wider_address_outcome_returns_error_without_rebuild() {
            assert_eq!(
                reject_unexpected_wider(Outcome::PowerOff).unwrap(),
                Outcome::PowerOff
            );
            let err = reject_unexpected_wider(Outcome::WiderAddress).unwrap_err();
            assert!(err.to_string().contains("wide-address"), "{err}");
        }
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
