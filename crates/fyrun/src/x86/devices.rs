//! Q35 policy for common CLI peripheral requests.
use crate::shared::device_options::Options;
use crate::shared::device_resources::{Console, Devices, local_mac};
use fyrun_control::protocol::PortForwardInfo;
use fyrun_devices::usb::UsbTrackpad;
use fyrun_host::net::NetMode;
use fyrun_machine_x86::{ConsoleConfig, Machine};
use fyrun_types::VmmError;
use std::sync::Arc;

type Result<T> = std::result::Result<T, VmmError>;

pub(super) fn open(opts: &Options<'_>) -> Result<Devices> {
    let mac = opts.network.as_ref().map(|config| {
        if config.mode == NetMode::Nat {
            [2, 0, 0, 0, 0, 1]
        } else {
            local_mac(1)
        }
    });
    Devices::open(opts, mac)
}

pub(super) fn forwards(devices: &Devices) -> Vec<PortForwardInfo> {
    devices
        .net
        .as_ref()
        .map(|(net, _)| super::boot_control::to_forward_infos(net.bound_forwards()))
        .unwrap_or_default()
}

pub(super) fn attach(devices: Devices, machine: &mut Machine, opts: &Options<'_>) -> Result<()> {
    if let Some((net, mac)) = devices.net {
        machine.attach_host_net(net, mac)?;
    }
    if let Some(peer) = devices.radio {
        machine.attach_wireless(peer, None)?;
    }
    if let Some(audio) = devices.audio {
        machine.attach_usb_audio(audio)?;
    }
    if opts.trackpad {
        machine.attach_usb_trackpad(UsbTrackpad::default())?;
    }
    if let Some(cable) = devices.cable {
        machine.attach_usb_host_transport(cable)?;
    }
    if let Some((tag, root, ro)) = opts.export {
        machine.attach_virtio_fs_dir(tag, root, ro)?;
    }
    if let Some(name) = opts.console {
        let config = ConsoleConfig {
            max_ports: 2,
            ..Default::default()
        };
        machine
            .attach_virtio_console(Arc::new(Console), config)?
            .console_add_port(1, name)?;
    }
    Ok(())
}
