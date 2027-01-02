//! ARM64 host backends and initial network state.
use super::args::Arm64Args;
use crate::shared::device_options::Options;
use crate::shared::device_resources::{Console, Devices};
use fyrun_control::protocol::PortForwardInfo;
use fyrun_devices::virtio::LocalDirFsBackend;
use fyrun_host::adapters::{HostAudioBackend, HostNetBackend};
use fyrun_machine_arm64::platform::{self, Arm64MachineBackends, FsExport};
use fyrun_types::{AudioDirection, BlockBackend, VmmError};
use std::sync::Arc;

type Result<T> = std::result::Result<T, VmmError>;

pub(super) fn prepare_backends(
    a: &mut Arm64Args<'_>,
    chosen: platform::FdtChosen,
    library: Option<Arc<fyrun_host::HostLibrary>>,
    writable_disks: &mut Vec<Arc<dyn BlockBackend>>,
) -> Result<(Arm64MachineBackends, Vec<PortForwardInfo>)> {
    let devices = Devices::open(&a.devices, None)?;
    let forwards = devices.forwards();
    let mut open_disk = |d: &crate::shared::device_options::Disk<'_>| -> Result<_> {
        let backend = d.open(&a.devices)?;
        if !d.ro {
            writable_disks.push(Arc::clone(&backend));
        }
        Ok(backend)
    };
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
        chosen,
        tuning_profile: a.profile.take(),
        virtio_gpu_display: a.display,
        ..Default::default()
    };
    attach_audio(a, &mut backends)?;
    attach(devices, &mut backends, &a.devices)?;
    if let Some(lib) = library {
        let opts = platform::NativeArm64GpuOptions {
            connected_displays: 0,
            loads_snapshot: a.load_state.is_some(),
        };
        // SAFETY: --reims-gpu-lib explicitly trusts the pinned native ABI. The
        // launcher pins the module through machine destruction and quiescence.
        backends = unsafe { backends.with_native_gpu_library(lib, opts) }?;
        if let Some(gpu) = &mut backends.native_gpu {
            gpu.import_guest_ram = a.reims_gpu_ram_import;
        }
    }
    Ok((backends, forwards))
}

fn attach_audio(a: &Arm64Args<'_>, backends: &mut Arm64MachineBackends) -> Result<()> {
    use crate::shared::device_resources::usb_audio;
    if a.config.profile != platform::Arm64MachineProfile::Vmapple {
        backends.usb_audio = a.devices.uac.then(|| usb_audio(true)).transpose()?;
        return Ok(());
    }

    // Reims-Go uses --usb-uac for vmapple. Connect the default guest speaker
    // and only recreate the extra USB device when a v1 snapshot requires it.
    let speaker = a.sound || a.devices.uac;
    backends.legacy_sound = a
        .load_state
        .map(platform::snapshot::requires_legacy_sound)
        .transpose()?
        .unwrap_or(false);
    if speaker {
        backends.audio_out = Some(Arc::new(HostAudioBackend::new(AudioDirection::Output)?));
    }
    if backends.legacy_sound {
        if a.microphone && !speaker {
            return Err(VmmError::InvalidConfig(
                "legacy microphone requires the original --usb-uac device".into(),
            ));
        }
        backends.usb_audio = speaker.then(|| usb_audio(a.microphone)).transpose()?;
    } else if a.microphone {
        backends.audio_in = Some(Arc::new(HostAudioBackend::new(AudioDirection::Input)?));
    }
    Ok(())
}

fn attach(devices: Devices, backends: &mut Arm64MachineBackends, opts: &Options<'_>) -> Result<()> {
    if let Some((net, _)) = devices.net {
        backends.net = Some(Arc::new(HostNetBackend::new(net)));
    }
    backends.net_mac = opts.net_mac;
    backends.wireless = devices.radio;
    backends.usb_trackpad = opts.trackpad;
    if let Some(cable) = devices.cable {
        backends.host_usb = Some(Box::new(cable));
    }
    #[cfg(windows)]
    if let Some(usb_host) = devices.usb_host {
        backends.host_usb = Some(Box::new(usb_host));
    }
    if let Some((tag, root, ro)) = opts.export {
        backends.virtio_fs = Some(FsExport {
            tag: tag.into(),
            backend: LocalDirFsBackend::new(root, ro)
                .map_err(|e| VmmError::Device(format!("--virtio-fs: {e}")))?,
            request_queues: 1,
        });
    }
    if opts.console.is_some() {
        backends.virtio_console = Some(platform::ConsoleConfig {
            backend: Arc::new(Console),
            ports: 2,
            cols: 80,
            rows: 25,
        });
    }
    Ok(())
}
