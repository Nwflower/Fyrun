//! Pure-workspace Q35 assembly for `fyrun boot`.

use std::fs;
use std::io;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use vmm_contracts::{BlockBackend, DiskFormat, GuestArch, VmConfig, VmmError};
use vmm_devices::PciSlot;
use vmm_devices::pc::routing::slot_gsi;
use vmm_devices::virtio::GpuDisplayConfig;
use vmm_host::net::{HostNet, NetConfig};
use vmm_machine_x86::boot_media::{bootconfig, cloud_init};
use vmm_machine_x86::{Boot, Machine, PlatformOptions, Topology, X86GuestProfile};
use vmm_storage::{MemoryImageBackend, Qcow2Backend, RawImageBackend, inspect_image};

use super::boot_control::to_forward_infos;
use super::boot_session::{BootExitReason, BootSessionConfig, ScriptedInput, run_session};
use super::boot_window::BootWindowHandles;
use crate::shared::cli_args::{
    AppError, BootArgs, EXIT_OK, EXIT_REBOOT, EXIT_TIMEOUT, MAX_VIRTIO_BLK_DISKS, unescape_input,
};

const BLK_SLOTS: [PciSlot; MAX_VIRTIO_BLK_DISKS] = [
    PciSlot::VirtioBlk,
    PciSlot::VirtioBlk2,
    PciSlot::VirtioBlk3,
    PciSlot::VirtioBlk4,
];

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

fn open_blk_disk(path: &Path, read_only: bool) -> Result<Arc<dyn BlockBackend>, VmmError> {
    let info = inspect_image(path)?;
    let backend: Arc<dyn BlockBackend> = match (info.format, read_only) {
        (DiskFormat::RawSparse, true) => Arc::new(RawImageBackend::open_read_only(path, 512)?),
        (DiskFormat::RawSparse, false) => Arc::new(RawImageBackend::open_read_write(path, 512)?),
        (DiskFormat::Qcow2V3, true) => Arc::new(Qcow2Backend::open_read_only(path)?),
        (DiskFormat::Qcow2V3, false) => Arc::new(Qcow2Backend::open_read_write(path)?),
    };
    Ok(backend)
}

fn disk_id(prefix: &str, index: usize) -> [u8; 20] {
    let label = format!("{prefix}-{:06}", index + 1);
    let mut id = [b' '; 20];
    let n = label.len().min(id.len());
    id[..n].copy_from_slice(&label.as_bytes()[..n]);
    id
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

fn synthesize_ovmf_vars(code_len: usize) -> Vec<u8> {
    let span: usize = if code_len < 2 << 20 { 2 << 20 } else { 4 << 20 };
    vec![0xFF; span.saturating_sub(code_len).max(4096)]
}

pub(crate) fn run_boot(b: BootArgs) -> Result<ExitCode, AppError> {
    let hints = vmm_host::apply_vmm_process_hints();
    for note in &hints.notes {
        eprintln!("[fyrun] process hints: {note}");
    }
    if let Some(path) = &b.native.save {
        super::snapshot::validate_snapshot_target(path).map_err(map_vmm_err)?;
    }
    let ram_bytes = (b.memory_mib as u64)
        .checked_mul(1024 * 1024)
        .ok_or_else(|| AppError::Cli("--memory-mib overflow".to_owned()))?;
    let mut cmdline = b.cmdline.clone();
    let has_bootconfig = b.bootconfig_path.is_some() || !b.bootconfig_params.is_empty();
    let mut scripted_inputs = Vec::with_capacity(b.pending_sends.len());
    for (pat, txt) in &b.pending_sends {
        scripted_inputs.push(ScriptedInput {
            after_expect: pat.clone(),
            delay: Duration::from_millis(b.send_delay_ms),
            bytes: unescape_input(txt).map_err(AppError::Cli)?,
        });
    }

    let (fw_code, fw_vars, bzimage, initrd) = if let Some(ref fw_code_path) = b.firmware_code_path {
        let code =
            fs::read(fw_code_path).map_err(|e| read_rt("--firmware-code", fw_code_path, e))?;
        let vars = match &b.firmware_vars_path {
            Some(p) => fs::read(p).map_err(|e| read_rt("--firmware-vars", p, e))?,
            None => synthesize_ovmf_vars(code.len()),
        };
        (Some(code), Some(vars), None, None)
    } else {
        let kernel_path = b.kernel_path.as_ref().ok_or_else(|| {
            AppError::Cli("either --kernel or --firmware-code is required".to_owned())
        })?;
        let kernel = fs::read(kernel_path).map_err(|e| read_rt("kernel", kernel_path, e))?;
        let mut rd = match &b.initrd_path {
            Some(p) => fs::read(p).map_err(|e| read_rt("initrd", p, e))?,
            None => Vec::new(),
        };
        if has_bootconfig {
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
            rd = bootconfig::append_bootconfig(&rd, &bc_text).map_err(AppError::Cli)?;
            cmdline = bootconfig::ensure_cmdline_bootconfig(&cmdline);
        }
        (None, None, Some(kernel), Some(rd))
    };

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
    let topology = Topology::new(
        profile
            .blueprint(u16::from(b.vcpu_count))
            .map_err(map_vmm_err)?,
        ram_bytes,
        None,
    )
    .map_err(map_vmm_err)?;
    let vm_cfg = VmConfig {
        arch: GuestArch::X86_64,
        vcpu_count: u16::from(b.vcpu_count),
        enable_x2apic: false,
        intercept_msr_gp: fw_code.is_some(),
        cpuid_policy: Vec::new(),
    };
    let boot = match (&fw_code, &fw_vars, &bzimage, &initrd) {
        (Some(code), Some(vars), _, _) => Boot::Ovmf { code, vars },
        (_, _, Some(image), Some(rd)) => Boot::Linux {
            bzimage: image,
            initrd: rd,
            cmdline: &cmdline,
        },
        _ => return Err(AppError::Cli("missing boot source".to_owned())),
    };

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

    let mut machine = Machine::whp_with_platform(
        topology,
        vm_cfg,
        boot,
        PlatformOptions {
            nographic: b.display.is_none(),
            ..Default::default()
        },
    )
    .map_err(map_vmm_err)?;

    for (idx, disk) in b.disks.iter().enumerate() {
        let backend = open_blk_disk(&disk.path, disk.read_only).map_err(map_vmm_err)?;
        machine
            .attach_virtio_blk_at(BLK_SLOTS[idx], backend, disk_id("FyRun-disk", idx))
            .map_err(map_vmm_err)?;
    }
    if let Some(iso) = cloud_init_iso {
        let slot_idx = b.disks.len();
        let backend = Arc::new(MemoryImageBackend::new(iso).map_err(map_vmm_err)?);
        machine
            .attach_virtio_blk_at(
                BLK_SLOTS[slot_idx],
                backend,
                disk_id("FyRun-cidata", slot_idx),
            )
            .map_err(map_vmm_err)?;
    }
    if let Some(ref nvme_path) = b.nvme {
        let info = inspect_image(nvme_path).map_err(map_vmm_err)?;
        let slot = PciSlot::NvmeSystem;
        let gsi = slot_gsi(slot, 0).map_err(map_vmm_err)?;
        machine
            .attach_image(slot, nvme_path, info.format, gsi)
            .map_err(map_vmm_err)?;
    }
    if let Some(net) = host_net {
        machine
            .attach_host_net(net, b.guest_mac)
            .map_err(map_vmm_err)?;
    }
    if b.enable_rng {
        machine.attach_host_rng().map_err(map_vmm_err)?;
    }

    let (window, screenshot_gpu) = if let Some((width, height)) = b.display {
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
        let shot_gpu = b.screenshot_out.is_some().then(|| Arc::clone(&gpu));
        let win = if b.native.window.requested() {
            Some((
                b.window_title.clone(),
                BootWindowHandles {
                    gpu,
                    keyboard,
                    tablet,
                    width,
                    height,
                },
            ))
        } else {
            None
        };
        (win, shot_gpu)
    } else {
        (None, None)
    };

    if let Some(path) = &b.native.load {
        super::snapshot::restore(&mut machine, path).map_err(map_vmm_err)?;
    }
    crate::shared::native_mode::prefault(&machine, b.native.prefault_bytes).map_err(map_vmm_err)?;
    let stdio_control = matches!(
        b.control,
        Some(vmm_core::control::ControlEndpointSpec::Stdio)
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
