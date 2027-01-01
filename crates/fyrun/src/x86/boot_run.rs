//! Pure-workspace Q35 assembly for `fyrun boot`.

use std::fs;
use std::io;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use fyrun_devices::virtio::GpuDisplayConfig;
use fyrun_host::net::{HostNet, NetConfig};
use fyrun_machine_x86::boot_media::cloud_init;
use fyrun_machine_x86::{BootDisk, BootMedia, Machine, PlatformOptions, Topology, X86GuestProfile};
use fyrun_types::VmmError;

use super::boot_session::{BootExitReason, BootSessionConfig, ScriptedInput, run_session};
use super::boot_window::{BootWindowHandles, WindowBackend};
use crate::shared::cli_args::{
    AppError, BootArgs, EXIT_OK, EXIT_REBOOT, EXIT_TIMEOUT, MAX_VIRTIO_BLK_DISKS, unescape_input,
};
use crate::shared::device_resources::to_forward_infos;

fn read_rt(what: &str, path: &Path, e: io::Error) -> AppError {
    AppError::Runtime(format!("failed to read {what} {}: {e}", path.display()))
}

fn map_vmm_err(e: VmmError) -> AppError {
    match e {
        VmmError::HypervisorUnavailable(msg) => AppError::WhpUnavailable(msg),
        VmmError::InvalidConfig(msg) => AppError::Cli(msg),
        other => AppError::Runtime(other.to_string()),
    }
}

fn build_cloud_init_iso(b: &BootArgs) -> Result<Option<Vec<u8>>, AppError> {
    if !b.has_cloud_init() {
        return Ok(None);
    }
    let user_data = match &b.ci_user_data_path {
        Some(p) => fs::read(p).map_err(|e| read_rt("--cloud-init-user-data", p, e))?,
        None => Vec::new(),
    };
    let meta_data = match &b.ci_meta_data_path {
        Some(p) => fs::read(p).map_err(|e| read_rt("--cloud-init-meta-data", p, e))?,
        None => cloud_init::DEFAULT_META_DATA.as_bytes().to_vec(),
    };
    let network_config = match &b.ci_net_cfg_path {
        Some(p) => Some(fs::read(p).map_err(|e| read_rt("--cloud-init-network-config", p, e))?),
        None => None,
    };
    cloud_init::build_nocloud_seed(&user_data, &meta_data, network_config.as_deref())
        .map(Some)
        .map_err(AppError::Runtime)
}

fn load_boot_media(b: &BootArgs, has_bootconfig: bool) -> Result<BootMedia, AppError> {
    let media = if let Some(ref fw_code_path) = b.firmware_code_path {
        let code =
            fs::read(fw_code_path).map_err(|e| read_rt("--firmware-code", fw_code_path, e))?;
        let vars = match &b.firmware_vars_path {
            Some(p) => Some(fs::read(p).map_err(|e| read_rt("--firmware-vars", p, e))?),
            None => None,
        };
        BootMedia::firmware(code, vars)
    } else {
        let kernel_path = b.kernel_path.as_ref().ok_or_else(|| {
            AppError::Cli("either --kernel or --firmware-code is required".to_owned())
        })?;
        let kernel = fs::read(kernel_path).map_err(|e| read_rt("kernel", kernel_path, e))?;
        let rd = match &b.initrd_path {
            Some(p) => fs::read(p).map_err(|e| read_rt("initrd", p, e))?,
            None => Vec::new(),
        };
        let config = if has_bootconfig {
            let mut bc_text = String::new();
            if let Some(ref p) = b.bootconfig_path {
                let file_text = fs::read_to_string(p).map_err(|e| read_rt("--bootconfig", p, e))?;
                bc_text.push_str(&file_text);
                if !bc_text.is_empty() && !bc_text.ends_with('\n') {
                    bc_text.push('\n');
                }
            }
            for line in &b.bootconfig_params {
                bc_text.push_str(line);
                bc_text.push('\n');
            }
            Some(bc_text)
        } else {
            None
        };
        BootMedia::linux(kernel, rd, b.cmdline.clone(), config.as_deref()).map_err(AppError::Cli)?
    };
    Ok(media)
}

#[derive(Default)]
struct BootDisplay {
    window: Option<(String, BootWindowHandles)>,
    screenshot_gpu: Option<Arc<fyrun_devices::virtio::VirtioPci>>,
}

fn attach_display(machine: &mut Machine, b: &BootArgs) -> Result<BootDisplay, AppError> {
    let Some((width, height)) = b.display else {
        return Ok(BootDisplay::default());
    };
    let gpu = machine
        .attach_virtio_gpu_kind(
            b.gpu_backend,
            GpuDisplayConfig {
                width,
                height,
                scanouts: 1,
            },
        )
        .map_err(map_vmm_err)?;
    let keyboard = machine.attach_virtio_keyboard().map_err(map_vmm_err)?;
    let tablet = machine.attach_virtio_tablet().map_err(map_vmm_err)?;
    let screenshot_gpu = b.screenshot_out.is_some().then(|| Arc::clone(&gpu));
    let window = if b.native.window.requested() {
        Some((
            b.window_title.clone(),
            BootWindowHandles {
                backend: WindowBackend::Virtio {
                    gpu,
                    keyboard,
                    tablet,
                },
                width,
                height,
            },
        ))
    } else {
        None
    };
    Ok(BootDisplay {
        window,
        screenshot_gpu,
    })
}

pub(crate) fn run_boot(b: BootArgs) -> Result<ExitCode, AppError> {
    let hints = fyrun_host::apply_vmm_process_hints();
    for note in &hints.notes {
        eprintln!("[fyrun] process hints: {note}");
    }
    if let Some(path) = &b.native.save {
        super::snapshot::validate_snapshot_target(path).map_err(map_vmm_err)?;
    }
    let ram_bytes = (b.memory_mib as u64)
        .checked_mul(1024 * 1024)
        .ok_or_else(|| AppError::Cli("--memory-mib overflow".to_owned()))?;
    let has_bootconfig = b.bootconfig_path.is_some() || !b.bootconfig_params.is_empty();
    let mut scripted_inputs = Vec::with_capacity(b.pending_sends.len());
    for (pat, txt) in &b.pending_sends {
        scripted_inputs.push(ScriptedInput {
            after_expect: pat.clone(),
            delay: Duration::from_millis(b.send_delay_ms),
            bytes: unescape_input(txt).map_err(AppError::Cli)?,
        });
    }

    let media = load_boot_media(&b, has_bootconfig)?;
    let cloud_init_iso = build_cloud_init_iso(&b)?;
    let total_blk = b.disks.len() + usize::from(cloud_init_iso.is_some());
    if total_blk > MAX_VIRTIO_BLK_DISKS {
        return Err(AppError::Cli(format!(
            "too many virtio-blk attachments ({total_blk}): maximum is {MAX_VIRTIO_BLK_DISKS}"
        )));
    }

    // Bind host networking BEFORE emitting `ready` so ephemeral forwards report real host ports.
    let (host_net, forwards) = if b.enable_net {
        let net = HostNet::bind(&NetConfig {
            guest_mac: b.guest_mac,
            port_forwards: b.port_forwards.clone(),
        })
        .map_err(map_vmm_err)?;
        let infos = to_forward_infos(net.bound_forwards());
        (Some(net), infos)
    } else {
        (None, Vec::new())
    };

    let profile = if has_bootconfig {
        X86GuestProfile::AndroidX86
    } else {
        X86GuestProfile::LinuxUefi
    };
    let topology = Topology::for_profile(profile, u16::from(b.vcpu_count), ram_bytes, None)
        .map_err(map_vmm_err)?;

    if b.verbose {
        eprintln!(
            "[fyrun] boot: profile={profile:?} cpus={} ram={}MiB disks={} nvme={} net={} forwards={}",
            b.vcpu_count,
            b.memory_mib,
            total_blk,
            b.nvme.is_some(),
            host_net.is_some(),
            forwards.len()
        );
    }

    let mut machine = Machine::boot_native(
        topology,
        &media,
        PlatformOptions {
            nographic: b.display.is_none(),
            ..Default::default()
        },
    )
    .map_err(map_vmm_err)?;

    if !b.firmware_vars_readonly
        && let (Some(code), Some(vars)) = (&b.firmware_code_path, &b.firmware_vars_path)
    {
        let paths = b
            .disks
            .iter()
            .map(|d| d.path.as_path())
            .chain(b.nvme.as_deref());
        super::devices::check_vars_disks(vars, paths).map_err(map_vmm_err)?;
        machine
            .bind_firmware_vars(code, vars)
            .map_err(map_vmm_err)?;
    }

    let disks: Vec<_> = b
        .disks
        .iter()
        .map(|disk| BootDisk {
            path: &disk.path,
            read_only: disk.read_only,
        })
        .collect();
    machine
        .attach_boot_storage(&disks, cloud_init_iso, b.nvme.as_deref())
        .map_err(map_vmm_err)?;
    if let Some(net) = host_net {
        machine
            .attach_host_net(net, b.guest_mac)
            .map_err(map_vmm_err)?;
    }
    if b.enable_rng {
        machine.attach_host_rng().map_err(map_vmm_err)?;
    }

    let BootDisplay {
        window,
        screenshot_gpu,
    } = attach_display(&mut machine, &b)?;

    if let Some(path) = &b.native.load {
        super::snapshot::restore(&mut machine, path).map_err(map_vmm_err)?;
    }
    machine
        .prefault_ram(b.native.prefault_bytes)
        .map_err(map_vmm_err)?;
    let stdio_control = matches!(
        b.control,
        Some(fyrun_control::protocol::ControlEndpointSpec::Stdio)
    );
    let interactive = !b.non_interactive
        && !b.quiet_serial
        && !stdio_control
        && b.expect.is_none()
        && scripted_inputs.is_empty();

    let report = run_session(
        machine,
        BootSessionConfig {
            control: b.control,
            native: b.native.window,
            priority: hints.memory_priority_applied,
            save: b.native.save,
            forwards,
            serial_log: b.serial_log,
            quiet_serial: b.quiet_serial,
            timeout: b.timeout_secs.map(Duration::from_secs),
            expect: b.expect.clone(),
            scripted_inputs,
            interactive,
            window,
            screenshot_gpu,
            screenshot_out: b.screenshot_out,
        },
    )
    .map_err(map_vmm_err)?;

    eprintln!(
        "\n[fyrun] stopped: reason={:?} elapsed={:.2}s vm_exits={} serial_bytes={} display_frames={}",
        report.reason,
        report.elapsed.as_secs_f64(),
        report.exit_count,
        report.serial_bytes,
        report.display_frames
    );

    if report.reason == BootExitReason::Timeout {
        return Ok(ExitCode::from(EXIT_TIMEOUT));
    }
    if b.expect.is_some() && report.reason != BootExitReason::ExpectedMatched {
        return Err(AppError::Runtime(format!(
            "expected pattern not observed before exit ({:?})",
            report.reason
        )));
    }
    let code = match report.reason {
        BootExitReason::Reboot => EXIT_REBOOT,
        BootExitReason::PowerOff
        | BootExitReason::ExpectedMatched
        | BootExitReason::UserEscape
        | BootExitReason::ForceStop
        | BootExitReason::Halted => EXIT_OK,
        BootExitReason::Timeout => EXIT_TIMEOUT,
    };
    Ok(ExitCode::from(code))
}
