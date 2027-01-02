//! Real Layer 3 device assembly for the ARM64 `vmapple` machine.
use super::backends::{
    DeterministicRng, LoopbackNet, LoopbackWlan, NullAudio, deterministic_disk_backend,
};
use super::fdt::FdtChosen;
pub use super::gpu::pci::ReimsGpuEndpoint;
use super::pcie::{BarTarget, PciEndpoint, PciHost};
use super::pl011::Pl011TxSink;
use super::{
    peripherals::{self, ConsoleConfig, FsExport, HostPort, UsbPorts},
    radio::Radio,
};
use fyrun_core::bus::DeviceBus;
use fyrun_devices::PciSlot;
use fyrun_devices::nvme::{NVME_BAR0_SIZE, NvmeController};
use fyrun_devices::usb::{XHCI_BAR0_SIZE, XhciController};
use fyrun_devices::virtio::{
    BAR_SIZE as VIRTIO_BAR_SIZE, GpuDisplayConfig, NetProfile, RngProfile, VirtioInput, VirtioPci,
};
use fyrun_devices::wireless::{BAR_SIZE as WLAN_BAR_SIZE, ReimsWlan};
use fyrun_memory::GuestMemoryManager;
use fyrun_types::{
    AudioDirection, BlockBackend, Gpa, GuestMemory, MmioHandler, VmapplePlatformConfig, VmmError,
};
use std::sync::{Arc, Weak};

pub const NET_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];

pub struct AttachedDevices {
    pub virtio_fs: Option<Arc<VirtioPci>>,
    pub virtio_console: Option<Arc<VirtioPci>>,
    pub(super) radio: Option<Radio>,
    pub(super) host_port: Option<HostPort>,
    pub display: GpuDisplayConfig,
    pub virtio_vsock: Option<Arc<VirtioPci>>,
    pub(super) stream_bridge: Option<Arc<super::vsock::StreamBridge>>,
    pub plugin: Option<Arc<super::plugin::Plugin>>,
    pub(crate) poll_net: bool,
    pub(crate) poll_audio: bool,
    pub gpu: Arc<ReimsGpuEndpoint>,
    pub nvme: Arc<NvmeController>,
    pub xhci: Arc<XhciController>,
    pub virtio_blk: Arc<VirtioPci>,
    pub virtio_net: Arc<VirtioPci>,
    pub virtio_gpu: Arc<VirtioPci>,
    pub virtio_sound: Vec<Arc<VirtioPci>>,
    pub(super) legacy_sound: bool,
    pub virtio_input_keyboard: Arc<VirtioPci>,
    pub virtio_input_tablet: Arc<VirtioPci>,
    pub virtio_rng: Arc<VirtioPci>,
    pub wlan: Arc<ReimsWlan>,
}

struct ReimsGpuEndpointProxy {
    dev: Weak<ReimsGpuEndpoint>,
}

impl PciEndpoint for ReimsGpuEndpointProxy {
    fn config_read(&self, offset: u16, width: usize) -> Result<u32, VmmError> {
        let dev = self
            .dev
            .upgrade()
            .ok_or_else(|| VmmError::Device("GPU endpoint closed".into()))?;
        dev.config_read(offset, width)
    }
    fn config_write(&self, offset: u16, width: usize, value: u32) -> Result<(), VmmError> {
        let dev = self
            .dev
            .upgrade()
            .ok_or_else(|| VmmError::Device("GPU endpoint closed".into()))?;
        dev.config_write(offset, width, value)
    }
    fn config_restored_by_codec(&self) -> bool {
        true
    }
}

struct NvmeEndpoint {
    dev: Arc<NvmeController>,
}

impl PciEndpoint for NvmeEndpoint {
    fn config_read(&self, offset: u16, width: usize) -> Result<u32, VmmError> {
        self.dev.config_read(offset, width as u8)
    }
    fn config_write(&self, offset: u16, width: usize, value: u32) -> Result<(), VmmError> {
        self.dev.config_write(offset, width as u8, value)
    }
    fn bar_targets(&self) -> Result<Vec<BarTarget>, VmmError> {
        let cfg = self.dev.pci_config()?;
        let base = cfg.bar0_gpa();
        let handler: Arc<dyn MmioHandler> = self.dev.clone();
        Ok(vec![BarTarget {
            bar: 0,
            base: (cfg.mem_space_enabled() && base != 0).then_some(Gpa(base)),
            size: NVME_BAR0_SIZE,
            handler,
        }])
    }
    fn config_restored_by_codec(&self) -> bool {
        true
    }
}

struct XhciEndpoint {
    dev: Arc<XhciController>,
}

impl PciEndpoint for XhciEndpoint {
    fn config_read(&self, offset: u16, width: usize) -> Result<u32, VmmError> {
        self.dev.config_read(offset, width as u8)
    }
    fn config_write(&self, offset: u16, width: usize, value: u32) -> Result<(), VmmError> {
        self.dev.config_write(offset, width as u8, value)
    }
    fn bar_targets(&self) -> Result<Vec<BarTarget>, VmmError> {
        let cfg = self.dev.pci_config()?;
        let base = cfg.bar0_gpa();
        let handler: Arc<dyn MmioHandler> = self.dev.clone();
        Ok(vec![BarTarget {
            bar: 0,
            base: (cfg.mem_space_enabled() && base != 0).then_some(Gpa(base)),
            size: XHCI_BAR0_SIZE,
            handler,
        }])
    }
    fn config_restored_by_codec(&self) -> bool {
        true
    }
}

pub(super) struct VirtioEndpoint {
    pub(super) dev: Arc<VirtioPci>,
}

impl PciEndpoint for VirtioEndpoint {
    fn config_read(&self, offset: u16, width: usize) -> Result<u32, VmmError> {
        self.dev.config_read(offset, width as u8)
    }
    fn config_write(&self, offset: u16, width: usize, value: u32) -> Result<(), VmmError> {
        self.dev.config_write(offset, width as u8, value)
    }
    fn bar_targets(&self) -> Result<Vec<BarTarget>, VmmError> {
        let command = self.dev.config_read(4, 2)?;
        let base = self.dev.bar0_gpa()?;
        let handler: Arc<dyn MmioHandler> = self.dev.clone();
        Ok(vec![BarTarget {
            bar: 0,
            base: (command & 2 != 0 && base != 0).then_some(Gpa(base)),
            size: VIRTIO_BAR_SIZE,
            handler,
        }])
    }
    fn config_restored_by_codec(&self) -> bool {
        true
    }
}

struct WlanEndpoint {
    dev: Arc<ReimsWlan>,
    intx: bool,
}

impl PciEndpoint for WlanEndpoint {
    fn config_read(&self, offset: u16, width: usize) -> Result<u32, VmmError> {
        let mut value = self.dev.config_read(offset, width as u8)?;
        // RWLN itself advertises MSI-X only. Expose INTA on this bridge
        // exactly when the worker mirrors its pending bit onto a GIC SPI.
        if self.intx && offset <= 0x3d && usize::from(0x3d - offset) < width {
            value |= 1 << ((0x3d - offset) * 8);
        }
        Ok(value)
    }
    fn config_write(&self, offset: u16, width: usize, value: u32) -> Result<(), VmmError> {
        self.dev.config_write(offset, width as u8, value)
    }
    fn bar_targets(&self) -> Result<Vec<BarTarget>, VmmError> {
        let cfg = self.dev.pci_config()?;
        let base = cfg.bar0_gpa();
        let handler: Arc<dyn MmioHandler> = self.dev.clone();
        Ok(vec![BarTarget {
            bar: 0,
            base: (cfg.mem_space_enabled() && base != 0).then_some(Gpa(base)),
            size: WLAN_BAR_SIZE,
            handler,
        }])
    }
    fn config_restored_by_codec(&self) -> bool {
        true
    }
}

fn blk_id() -> [u8; 20] {
    let mut id = [0u8; 20];
    id[..16].copy_from_slice(b"fyrun-blk0\0\0\0\0\0\0");
    id
}

/// Optional external device backends and FDT `/chosen` overrides for [`super::Arm64Machine`].
#[derive(Default)]
pub struct Arm64MachineBackends {
    pub vmapple_firmware: Option<Vec<u8>>,
    pub vmapple_aux_disk: Option<Arc<dyn BlockBackend>>,
    /// Back the writable configuration page with guest memory for direct CPU loads.
    pub vmapple_cfg_memory: bool,
    pub vmapple_ecid: u64,
    pub vmapple_rng_seed: u32,
    pub wireless: Option<fyrun_host::wireless::WirelessBusPeer>,
    pub virtio_fs: Option<FsExport>,
    pub virtio_console: Option<ConsoleConfig>,
    pub usb_audio: Option<fyrun_devices::usb::UsbAudioDevice>,
    pub usb_trackpad: bool,
    pub host_usb: Option<Box<dyn fyrun_host::usb::HostUsbTransport>>,
    pub vsock: Option<Arc<dyn super::vsock::MachineVsockBackend>>,
    pub plugin: Option<super::plugin::Plugin>,
    pub nvme_disk: Option<Arc<dyn BlockBackend>>,
    pub virtio_blk_disk: Option<Arc<dyn BlockBackend>>,
    pub tx_sink: Option<Pl011TxSink>,
    pub chosen: FdtChosen,
    pub net: Option<Arc<dyn fyrun_devices::virtio::NetBackend>>,
    /// Initial address for the VirtIO NIC, applied before the backend goes live.
    pub net_mac: Option<[u8; 6]>,
    pub audio_out: Option<Arc<dyn fyrun_types::AudioBackend>>,
    pub audio_in: Option<Arc<dyn fyrun_types::AudioBackend>>,
    /// Preserve the mandatory output slot for pre-optional-audio snapshots.
    pub legacy_sound: bool,
    pub gpu_backend_factory: Option<fyrun_gpu_reims::BackendFactory>,
    pub native_gpu: Option<super::NativeArm64GpuLibrary>,
    pub virtio_gpu_display: Option<GpuDisplayConfig>,
    pub tuning_profile: Option<fyrun_types::TuningProfile>,
}

pub fn attach_all_with_backends(
    pci: &Arc<PciHost>,
    bus: &Arc<DeviceBus>,
    mem: &Arc<GuestMemoryManager>,
    config: &VmapplePlatformConfig,
    backends: Arm64MachineBackends,
) -> Result<AttachedDevices, VmmError> {
    let mem_dyn: Arc<dyn GuestMemory> = mem.clone();

    let poll_net = backends.net.is_some();
    let poll_audio = backends.audio_out.is_some() || backends.audio_in.is_some();
    if let Some(audio) = &backends.audio_in
        && audio.direction() != AudioDirection::Input
    {
        return Err(VmmError::InvalidConfig(
            "expected input audio backend".into(),
        ));
    }
    if let Some(audio) = &backends.audio_out
        && audio.direction() != AudioDirection::Output
    {
        return Err(VmmError::InvalidConfig(
            "expected output audio backend".into(),
        ));
    }
    let gpu = attach_graphics(
        pci,
        bus,
        mem,
        config,
        backends.native_gpu,
        backends.gpu_backend_factory,
    )?;

    let nvme_slot = PciSlot::NvmeSystem as u8;
    let nvme_backend = match backends.nvme_disk {
        Some(disk) => disk,
        None => deterministic_disk_backend()?,
    };
    let nvme = Arc::new(NvmeController::new(
        mem_dyn.clone(),
        nvme_backend,
        pci.intx_sink(nvme_slot),
        pci.intx_gsi(nvme_slot, 0),
    )?);
    pci.attach(nvme_slot, Box::new(NvmeEndpoint { dev: nvme.clone() }))?;

    let (xhci, host_port) = attach_usb(
        pci,
        &mem_dyn,
        backends.usb_audio,
        backends.usb_trackpad,
        backends.host_usb,
    )?;
    let virtio_fs = backends
        .virtio_fs
        .map(|fs| peripherals::attach_fs(pci, mem_dyn.clone(), fs))
        .transpose()?;
    let virtio_console = backends
        .virtio_console
        .map(|console| peripherals::attach_console(pci, mem_dyn.clone(), console))
        .transpose()?;

    let blk_slot = PciSlot::VirtioBlk as u8;
    let profile = super::vmapple_machine::root_profile(pci, &backends.virtio_blk_disk);
    let blk_backend = match backends.virtio_blk_disk {
        Some(disk) => disk,
        None => deterministic_disk_backend()?,
    };
    let virtio_blk = Arc::new(VirtioPci::block_at_with_profile(
        PciSlot::VirtioBlk,
        mem_dyn.clone(),
        pci.intx_sink(blk_slot),
        pci.intx_gsi(blk_slot, 0),
        blk_backend,
        blk_id(),
        profile,
    )?);
    attach_virtio(pci, blk_slot, &virtio_blk)?;

    let net_slot = PciSlot::VirtioNet as u8;
    let net_profile = if pci.gic().v2m().is_some() {
        NetProfile::Vmapple
    } else {
        NetProfile::Standard
    };
    let virtio_net = Arc::new(VirtioPci::net_with_profile(
        mem_dyn.clone(),
        pci.intx_sink(net_slot),
        pci.intx_gsi(net_slot, 0),
        backends
            .net
            .unwrap_or_else(|| Arc::new(LoopbackNet::default())),
        backends.net_mac.unwrap_or(NET_MAC),
        net_profile,
    )?);
    attach_virtio(pci, net_slot, &virtio_net)?;

    let gpu_virtio_slot = PciSlot::VirtioGpu as u8;
    let display = backends.virtio_gpu_display.unwrap_or(GpuDisplayConfig {
        width: 640,
        height: 480,
        scanouts: 1,
    });
    let virtio_gpu = Arc::new(VirtioPci::gpu(
        mem_dyn.clone(),
        pci.intx_sink(gpu_virtio_slot),
        pci.intx_gsi(gpu_virtio_slot, 0),
        display,
    )?);
    attach_virtio(pci, gpu_virtio_slot, &virtio_gpu)?;

    let output = backends.audio_out.or_else(|| {
        backends.legacy_sound.then(|| {
            Arc::new(NullAudio::new(AudioDirection::Output)) as Arc<dyn fyrun_types::AudioBackend>
        })
    });
    let mut virtio_sound = Vec::new();
    for (slot, backend) in [
        (PciSlot::VirtioSoundOut, output),
        (PciSlot::VirtioSoundIn, backends.audio_in),
    ] {
        let Some(backend) = backend else { continue };
        let slot = slot as u8;
        let dev = Arc::new(VirtioPci::sound(
            mem_dyn.clone(),
            pci.intx_sink(slot),
            pci.intx_gsi(slot, 0),
            backend,
        ));
        attach_virtio(pci, slot, &dev)?;
        virtio_sound.push(dev);
    }

    let kbd_slot = PciSlot::VirtioInputKeyboard as u8;
    let virtio_input_keyboard = Arc::new(VirtioPci::input(
        mem_dyn.clone(),
        pci.intx_sink(kbd_slot),
        pci.intx_gsi(kbd_slot, 0),
        VirtioInput::Keyboard,
    ));
    attach_virtio(pci, kbd_slot, &virtio_input_keyboard)?;

    let tablet_slot = PciSlot::VirtioInputTablet as u8;
    let virtio_input_tablet = Arc::new(VirtioPci::input(
        mem_dyn.clone(),
        pci.intx_sink(tablet_slot),
        pci.intx_gsi(tablet_slot, 0),
        VirtioInput::Tablet,
    ));
    attach_virtio(pci, tablet_slot, &virtio_input_tablet)?;

    let rng_slot = PciSlot::VirtioRng as u8;
    let virtio_rng = Arc::new(VirtioPci::rng_with_profile(
        mem_dyn.clone(),
        pci.intx_sink(rng_slot),
        pci.intx_gsi(rng_slot, 0),
        DeterministicRng::default(),
        if pci.gic().v2m().is_some() {
            RngProfile::AppleVmapple
        } else {
            RngProfile::Standard
        },
    ));
    attach_virtio(pci, rng_slot, &virtio_rng)?;

    let stream_bridge = backends.vsock.as_ref().and_then(|backend| {
        let typed: Arc<dyn std::any::Any + Send + Sync> = backend.clone();
        typed.downcast::<super::vsock::StreamBridge>().ok()
    });
    let virtio_vsock = if let Some(backend) = backends.vsock {
        if backend.guest_cid() == u64::MAX {
            return Err(VmmError::InvalidConfig("reserved vsock CID".into()));
        }
        let slot = PciSlot::VirtioVsock as u8;
        let dev = Arc::new(VirtioPci::vsock(
            mem_dyn.clone(),
            pci.intx_sink(slot),
            pci.intx_gsi(slot, 0),
            backend,
        )?);
        attach_virtio(pci, slot, &dev)?;
        Some(dev)
    } else {
        None
    };

    let wlan_slot = PciSlot::ReimsWlan as u8;
    let (wlan, radio) = if let Some(peer) = backends.wireless {
        let (wlan, radio) = Radio::attach(peer, pci, mem_dyn, &xhci)?;
        (wlan, Some(radio))
    } else {
        (
            Arc::new(ReimsWlan::new(
                mem_dyn,
                pci.intx_sink(wlan_slot),
                Arc::new(LoopbackWlan::default()),
                [0x52, 0x54, 0x00, 0xaa, 0xbb, 0xcc],
            )?),
            None,
        )
    };
    pci.attach(
        wlan_slot,
        Box::new(WlanEndpoint {
            dev: wlan.clone(),
            intx: radio.is_some(),
        }),
    )?;

    Ok(AttachedDevices {
        virtio_fs,
        virtio_console,
        host_port,
        radio,
        display,
        virtio_vsock,
        stream_bridge,
        plugin: backends.plugin.map(Arc::new),
        poll_net,
        poll_audio,
        gpu,
        nvme,
        xhci,
        virtio_blk,
        virtio_net,
        virtio_gpu,
        virtio_sound,
        legacy_sound: backends.legacy_sound,
        virtio_input_keyboard,
        virtio_input_tablet,
        virtio_rng,
        wlan,
    })
}

fn attach_virtio(pci: &PciHost, slot: u8, dev: &Arc<VirtioPci>) -> Result<(), VmmError> {
    pci.attach(slot, Box::new(VirtioEndpoint { dev: dev.clone() }))
}

fn attach_graphics(
    pci: &Arc<PciHost>,
    bus: &Arc<DeviceBus>,
    mem: &Arc<GuestMemoryManager>,
    config: &VmapplePlatformConfig,
    native: Option<super::NativeArm64GpuLibrary>,
    factory: Option<fyrun_gpu_reims::BackendFactory>,
) -> Result<Arc<ReimsGpuEndpoint>, VmmError> {
    let gpu_slot = PciSlot::ReimsGraphics as u8;
    let gpu = Arc::new(match (native, factory) {
        (Some(_), Some(_)) => {
            return Err(VmmError::InvalidConfig(
                "multiple ARM64 GPU backends".into(),
            ));
        }
        (Some(native), None) => {
            ReimsGpuEndpoint::new_native(gpu_slot, bus.clone(), mem.clone(), pci, config, native)?
        }
        (None, Some(factory)) => ReimsGpuEndpoint::with_factory(
            gpu_slot,
            bus.clone(),
            mem.clone(),
            pci,
            config,
            factory,
        )?,
        (None, None) => {
            ReimsGpuEndpoint::new_mock(gpu_slot, bus.clone(), mem.clone(), pci, config)?
        }
    });
    pci.attach(
        gpu_slot,
        Box::new(ReimsGpuEndpointProxy {
            dev: Arc::downgrade(&gpu),
        }),
    )?;
    Ok(gpu)
}

fn attach_usb(
    pci: &Arc<PciHost>,
    mem_dyn: &Arc<dyn GuestMemory>,
    usb_audio: Option<fyrun_devices::usb::UsbAudioDevice>,
    usb_trackpad: bool,
    host_usb: Option<Box<dyn fyrun_host::usb::HostUsbTransport>>,
) -> Result<(Arc<XhciController>, Option<HostPort>), VmmError> {
    let xhci_slot = PciSlot::Xhci as u8;
    let xhci = Arc::new(XhciController::new(
        mem_dyn.clone(),
        pci.intx_sink(xhci_slot),
        pci.intx_gsi(xhci_slot, 0),
    ));
    pci.attach(xhci_slot, Box::new(XhciEndpoint { dev: xhci.clone() }))?;

    if let Some(audio) = usb_audio {
        xhci.attach_audio(UsbPorts::AUDIO, audio)?;
    }
    if usb_trackpad {
        xhci.attach_trackpad(UsbPorts::TRACKPAD)?;
    }
    let host_port = host_usb
        .map(|host| HostPort::attach(&xhci, host))
        .transpose()?;
    Ok((xhci, host_port))
}
