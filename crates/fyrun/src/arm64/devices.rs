//! ARM64 host backends and initial network state.
use crate::shared::device_options::Options;
use crate::shared::device_resources::{Console, Devices};
use fyrun_devices::virtio::LocalDirFsBackend;
use fyrun_host::adapters::HostNetBackend;
use fyrun_machine_arm64::platform::{self, Arm64MachineBackends, FsExport};
use fyrun_types::VmmError;
use std::sync::Arc;

type Result<T> = std::result::Result<T, VmmError>;

pub(super) fn attach(
    devices: Devices,
    backends: &mut Arm64MachineBackends,
    opts: &Options<'_>,
) -> Result<()> {
    if let Some((net, _)) = devices.net {
        backends.net = Some(Arc::new(HostNetBackend::new(net)));
    }
    backends.net_mac = opts.net_mac;
    backends.wireless = devices.radio;
    backends.usb_audio = devices.audio;
    backends.usb_trackpad = opts.trackpad;
    if let Some(cable) = devices.cable {
        backends.host_usb = Some(Box::new(cable));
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
