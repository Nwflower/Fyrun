//! Open host resources only after syntax and endpoint conflict checks.
use super::device_options::Options;
use fyrun_control::protocol::PortForwardInfo;
use fyrun_devices::{
    usb::{AudioClass, UsbAudioDevice},
    virtio::{ConsoleBackend, SendOutcome},
};
use fyrun_host::adapters::HostAudioBackend;
use fyrun_host::{
    net::{BoundPortForward, HostNet},
    usb::VirtualUsbCableHost,
    wireless::WirelessBusPeer,
};
use fyrun_types::{AudioDirection, VmmError};
use std::{
    io::{self, Write},
    sync::Arc,
};

type Result<T> = std::result::Result<T, VmmError>;

pub(crate) struct Console;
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
pub(crate) fn local_mac(kind: u8) -> [u8; 6] {
    let [a, b, c, d] = std::process::id().to_be_bytes();
    [2, kind, a, b, c, d]
}

pub struct Devices {
    pub(crate) net: Option<(HostNet, [u8; 6])>,
    pub(crate) radio: Option<WirelessBusPeer>,
    pub(crate) cable: Option<VirtualUsbCableHost>,
    #[cfg(windows)]
    pub(crate) usb_host: Option<fyrun_host::usb::winusb::WinUsb>,
    pub(crate) audio: Option<UsbAudioDevice>,
}

/// Convert the actual listener addresses, including OS-assigned ephemeral ports.
pub(crate) fn to_forward_infos(forwards: &[BoundPortForward]) -> Vec<PortForwardInfo> {
    forwards
        .iter()
        .map(|pf| PortForwardInfo {
            proto: pf.proto.to_owned(),
            host: pf.host.clone(),
            guest: pf.guest,
        })
        .collect()
}

impl Devices {
    pub fn forwards(&self) -> Vec<PortForwardInfo> {
        self.net
            .as_ref()
            .map(|(net, _)| to_forward_infos(net.bound_forwards()))
            .unwrap_or_default()
    }

    pub fn open(opts: &Options<'_>, guest_mac: Option<[u8; 6]>) -> Result<Self> {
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
                if let Some(mac) = guest_mac {
                    config.guest_mac = mac;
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
            #[cfg(windows)]
            usb_host: opts
                .usb_host
                .map(|path| {
                    fyrun_host::usb::winusb::WinUsb::open(path)
                        .map_err(|e| VmmError::Device(format!("--usb-host {path}: {e:?}")))
                })
                .transpose()?,
            audio: opts.uac.then(audio).transpose()?,
        })
    }
}

impl super::device_options::Disk<'_> {
    pub fn open(&self, opts: &Options<'_>) -> Result<Arc<dyn fyrun_types::BlockBackend>> {
        use fyrun_storage::{BackingPolicy, DiskFormat, Qcow2Backend, RawImageBackend, qcow2_img};
        // inspect_image applies the default directory policy before the caller can
        // authorize parent-relative names. Let the selected backend validate the chain.
        let p = self.path;
        Ok(match (qcow2_img::detect(p)?, self.ro) {
            (DiskFormat::RawSparse, true) => Arc::new(RawImageBackend::open_read_only(p, 512)?),
            (DiskFormat::RawSparse, false) => Arc::new(RawImageBackend::open_read_write(p, 512)?),
            (DiskFormat::Qcow2V3, ro) => {
                let policy = if opts.backing_roots.is_empty() {
                    BackingPolicy::default()
                } else {
                    BackingPolicy::WithinRoots(opts.backing_roots.clone())
                };
                Arc::new(Qcow2Backend::open_with_backing_policy(p, !ro, policy)?)
            }
        })
    }
}

/// Rejects mounting the same underlying file in both slots when either slot is writable.
pub(crate) fn ensure_distinct_disks(
    nvme: Option<&super::device_options::Disk<'_>>,
    virtio_blk: Option<&super::device_options::Disk<'_>>,
) -> Result<()> {
    let (Some(a), Some(b)) = (nvme, virtio_blk) else {
        return Ok(());
    };
    if a.ro && b.ro {
        return Ok(());
    }
    if fyrun_host::fs_ops::file_identity(a.path)? == fyrun_host::fs_ops::file_identity(b.path)? {
        return Err(VmmError::Device(
            "a writable image cannot occupy both disk slots (same underlying file)".into(),
        ));
    }
    Ok(())
}
