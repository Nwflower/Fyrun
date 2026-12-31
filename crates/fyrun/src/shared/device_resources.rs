//! Open host resources only after syntax and endpoint conflict checks.
use super::device_options::Options;
use std::{
    io::{self, Write},
    sync::Arc,
};
use vmm_arm64_exec::platform::{self, Arm64MachineBackends, FsExport};
use vmm_contracts::{AudioDirection, VmmError};
use vmm_devices::{
    usb::{AudioClass, UsbAudioDevice, UsbTrackpad},
    virtio::{ConsoleBackend, LocalDirFsBackend, SendOutcome},
};
use vmm_host::{
    net::{HostNet, NetMode},
    usb::VirtualUsbCableHost,
    wireless::WirelessBusPeer,
};
use vmm_machine_x86::{ConsoleConfig, Machine};
use vmm_runtime::{HostAudioBackend, HostNetBackend};

type Result<T> = std::result::Result<T, VmmError>;

struct Console;
impl ConsoleBackend for Console {
    fn send(&self, _: u32, data: &[u8]) -> Result<SendOutcome> {
        io::stderr()
            .lock()
            .write_all(data)
            .map_err(|e| VmmError::Device(format!("console: {e}")))?;
        Ok(SendOutcome::Sent)
    }
}

fn audio() -> Result<UsbAudioDevice> {
    UsbAudioDevice::new(
        AudioClass::Uac2,
        Some(Box::new(HostAudioBackend::new(AudioDirection::Output)?)),
        Some(Box::new(HostAudioBackend::new(AudioDirection::Input)?)),
    )
    .map_err(|e| VmmError::Device(format!("--usb-uac: {e:?}")))
}

// One VM per CLI process. Distinguish simultaneously live wired and radio peers.
fn local_mac(kind: u8) -> [u8; 6] {
    let [a, b, c, d] = std::process::id().to_be_bytes();
    [2, kind, a, b, c, d]
}

pub struct Devices {
    net: Option<(HostNet, [u8; 6])>,
    radio: Option<WirelessBusPeer>,
    cable: Option<VirtualUsbCableHost>,
    audio: Option<UsbAudioDevice>,
}

impl Devices {
    pub fn open(opts: &Options<'_>, arm: bool) -> Result<Self> {
        if let Some((_, root, _)) = opts.export {
            let meta = root
                .metadata()
                .map_err(|e| VmmError::Device(format!("--virtio-fs {}: {e}", root.display())))?;
            if !meta.is_dir() {
                return Err(VmmError::Device(format!(
                    "--virtio-fs {} is not a directory",
                    root.display()
                )));
            }
        }
        let net = match opts.network.clone() {
            Some(mut config) => {
                if !arm {
                    config.guest_mac = if config.mode == NetMode::Nat {
                        [2, 0, 0, 0, 0, 1]
                    } else {
                        local_mac(1)
                    };
                }
                let mac = config.guest_mac;
                Some((HostNet::bind(config)?, mac))
            }
            None => None,
        };
        Ok(Self {
            net,
            radio: opts
                .radio
                .as_ref()
                .map(|addr| WirelessBusPeer::connect(addr, local_mac(2)))
                .transpose()?,
            cable: opts
                .cable
                .as_ref()
                .map(|(addr, host)| crate::cmd::usb_cable::connect(addr, host))
                .transpose()?,
            audio: opts.uac.then(audio).transpose()?,
        })
    }

    pub fn forwards(&self) -> Vec<vmm_core::control::PortForwardInfo> {
        self.net
            .as_ref()
            .map(|(net, _)| crate::x86::boot_control::to_forward_infos(net.bound_forwards()))
            .unwrap_or_default()
    }

    pub fn attach_q35(self, machine: &mut Machine, opts: &Options<'_>) -> Result<()> {
        if let Some((net, mac)) = self.net {
            machine.attach_host_net(net, mac)?;
        }
        if let Some(peer) = self.radio {
            machine.attach_wireless(peer, None)?;
        }
        if let Some(audio) = self.audio {
            machine.attach_usb_audio(audio)?;
        }
        if opts.trackpad {
            machine.attach_usb_trackpad(UsbTrackpad::default())?;
        }
        if let Some(cable) = self.cable {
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

    pub fn attach_arm64(
        self,
        backends: &mut Arm64MachineBackends,
        opts: &Options<'_>,
    ) -> Result<()> {
        if let Some((net, _)) = self.net {
            backends.net = Some(Arc::new(HostNetBackend::new(net)));
        }
        backends.wireless = self.radio;
        backends.usb_audio = self.audio;
        backends.usb_trackpad = opts.trackpad;
        if let Some(cable) = self.cable {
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
}

// The platform constructor fixes NET_MAC. Initialize its still-unpublished NIC
// from the same model's clean power-on state, without editing codec bytes.
// resume() also commits the address to the host backend before guest execution.
pub fn set_arm_mac(
    machine: &platform::Arm64Machine,
    backend: Option<Arc<dyn vmm_devices::virtio::NetBackend>>,
    mac: [u8; 6],
) -> Result<()> {
    use vmm_contracts::VmStateCodec;
    use vmm_devices::{PciSlot, virtio::VirtioPci};
    let slot = PciSlot::VirtioNet as u8;
    let initial = VirtioPci::net(
        machine.memory().clone(),
        machine.pci().intx_sink(slot),
        machine.pci().intx_gsi(slot, 0),
        backend.unwrap_or_else(|| Arc::new(platform::backends::LoopbackNet::default())),
        mac,
    )?;
    let mut bytes = Vec::new();
    initial.save_to(&mut bytes)?;
    let nic = &machine.devices().virtio_net;
    nic.quiesce()?;
    crate::arm64::snapshot::combine(
        nic.load_from(initial.state_version(), &mut bytes.as_slice()),
        nic.resume(),
    )
}

impl super::device_options::Disk<'_> {
    pub fn open(&self, opts: &Options<'_>) -> Result<Arc<dyn vmm_contracts::BlockBackend>> {
        use vmm_storage::{BackingPolicy, DiskFormat, Qcow2Backend, RawImageBackend, qcow2_img};
        // inspect_image applies the default directory policy before the caller can
        // authorize parent-relative names. Let the selected backend validate the chain.
        let p = self.path;
        Ok(match (qcow2_img::detect(p)?, self.ro) {
            (DiskFormat::RawSparse, true) => Arc::new(RawImageBackend::open_read_only(p, 512)?),
            (DiskFormat::RawSparse, false) => Arc::new(RawImageBackend::open_read_write(p, 512)?),
            (DiskFormat::Qcow2V3, ro) => {
                let policy = opts
                    .backing_root
                    .clone()
                    .map(BackingPolicy::WithinRoot)
                    .unwrap_or_default();
                Arc::new(Qcow2Backend::open_with_backing_policy(p, !ro, policy)?)
            }
        })
    }
}
