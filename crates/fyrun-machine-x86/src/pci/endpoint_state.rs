//! A machine section adds the PCI sizing latch to the controller's own wire image.
//! Disposable decoders have independent handles and never drive live guest I/O.
use crate::{
    BarPreflight, Result,
    gpu::preflight::GpuModel,
    pci::endpoints::Controller,
    vmstate::{bytes, state},
};
use fyrun_devices::{
    PciSlot,
    nvme::NvmeController,
    usb::XhciController,
    virtio::{NetBackend, RngBackend, SendOutcome, VirtioInput, VirtioPci},
};
use fyrun_memory::GuestMemoryManager;
use fyrun_types::{
    AudioBackend, AudioDirection, AudioFormat, BlockBackend, BlockCaps, IrqSink, MemoryLayout,
    MsiMessage, VmStateCodec, VsockBackend, VsockPacket,
};
use std::{
    io::{Read, Write},
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering::Relaxed},
    },
};

#[derive(Clone)]
pub(crate) enum Model {
    Hda,
    Nvme(BlockCaps),
    Xhci(Arc<std::sync::OnceLock<[u8; 6]>>),
    Wlan([u8; 6], bool, fyrun_types::AddressSpacePlan),
    Gpu(GpuModel),
    Input(VirtioInput),
    Rng,
    Vsock(u64),
    Fs(crate::pci::virtio_exports::FsModel),
    Console(crate::ConsoleConfig),
    Net([u8; 6]),
    Sound(AudioDirection),
    Block(BlockCaps, [u8; 20]),
}
fn detached_xhci(
    id: Option<&[u8; 6]>,
    gsi: u32,
    ram: Arc<GuestMemoryManager>,
) -> Result<XhciController> {
    let hc = XhciController::new(ram, Arc::new(Isolated), gsi);
    if let Some(id) = id {
        hc.attach_bluetooth(
            crate::BT_PORT,
            fyrun_devices::wireless::UsbReimsBt::new(Arc::new(crate::HostBtAdapter::detached(*id))),
        )?;
    }
    Ok(hc)
}
impl Model {
    fn decode(self, section: &EndpointState, r: &mut dyn Read, bars: &BarPreflight) -> Result<()> {
        let ram = Arc::new(GuestMemoryManager::empty(MemoryLayout::macos_q35())?);
        let irq = Arc::new(Isolated);
        let gsi = section.gsi;
        let ctrl = match self {
            Self::Hda => {
                let ctrl = fyrun_devices::pc::hda::HdaController::new(
                    ram,
                    irq,
                    gsi,
                    Arc::new(Isolated),
                    None,
                )?;
                return section.validate(ctrl, r, bars);
            }
            Self::Nvme(caps) => {
                return section.validate(
                    NvmeController::new(ram, Arc::new(Geometry(caps)), irq, gsi)?
                        .for_slot(section.slot)?,
                    r,
                    bars,
                );
            }
            Self::Xhci(identity) => {
                return section.validate(detached_xhci(identity.get(), gsi, ram)?, r, bars);
            }
            Self::Wlan(id, host, plan) => {
                let probe = crate::wireless::ProbeRam::new(plan)?;
                let backend = Arc::new(crate::HostWlanAdapter::detached(id, host));
                let ctrl =
                    fyrun_devices::wireless::ReimsWlan::new(Arc::new(probe), irq, backend, id)?;
                return section.validate(ctrl, r, bars);
            }
            Self::Net(mac) => VirtioPci::net(ram, irq, gsi, Arc::new(Isolated), mac)?,
            Self::Fs(model) => model.decoder(ram, irq, gsi)?,
            Self::Console(c) => VirtioPci::console(
                ram,
                irq,
                gsi,
                Arc::new(crate::pci::virtio_exports::Isolated),
                c.max_ports,
                c.cols,
                c.rows,
            )?,
            Self::Sound(dir) => VirtioPci::sound(ram, irq, gsi, Arc::new(Stream(dir))),
            Self::Block(caps, id) => {
                VirtioPci::block_at(section.slot, ram, irq, gsi, Arc::new(Geometry(caps)), id)?
            }
            Self::Gpu(model) => model.decoder(irq, gsi)?,
            Self::Input(kind) => VirtioPci::input(ram, irq, gsi, kind),
            Self::Vsock(cid) => VirtioPci::vsock(ram, irq, gsi, Arc::new(DetachedVsock(cid)))?,
            Self::Rng => VirtioPci::rng(ram, irq, gsi, Isolated),
        };
        section.validate(ctrl, r, bars)
    }
}

enum Target {
    Live(Arc<dyn VmStateCodec>),
    Detached(Model, Arc<BarPreflight>),
}
pub(crate) struct EndpointState {
    target: Target,
    kind: &'static str,
    slot: PciSlot,
    gsi: u32,
    version: u32,
    mask: u8,
    pub probe: AtomicU8,
}
impl EndpointState {
    pub fn new(
        ctrl: Arc<dyn VmStateCodec>,
        slot: PciSlot,
        gsi: u32,
        wide: bool,
        dax: bool,
    ) -> Self {
        Self {
            kind: ctrl.device_kind(),
            version: ctrl.state_version(),
            slot,
            gsi,
            target: Target::Live(ctrl),
            mask: if dax {
                13
            } else if wide {
                3
            } else {
                1
            },
            probe: AtomicU8::new(0),
        }
    }
    fn validate<C: Controller>(
        &self,
        ctrl: C,
        r: &mut dyn Read,
        bars: &BarPreflight,
    ) -> Result<()> {
        if ctrl.device_kind() != self.kind || ctrl.state_version() != self.version {
            return Err(state("PCI staging model mismatch"));
        }
        ctrl.quiesce()?;
        ctrl.load_from(self.version, r)?;
        // Controller config excludes the wrapper's BAR sizing latch.
        if ctrl.read(4, 2)? & 2 != 0 {
            let mut base = u64::from(ctrl.read(16, 4)? & !15);
            if C::WIDE {
                base |= u64::from(ctrl.read(20, 4)?) << 32;
            }
            if base != 0 {
                bars.reserve(&format!("{} BAR0", self.kind), base, C::SIZE)?;
            }
            if let Target::Detached(Model::Fs(model), _) = &self.target
                && let Some(size) = model.dax
            {
                let base =
                    u64::from(ctrl.read(32, 4)? & !15) | (u64::from(ctrl.read(36, 4)?) << 32);
                if base != 0 {
                    bars.reserve("virtio-fs BAR4", base, size)?;
                }
            }
        }
        Ok(())
    }
    pub fn detached(&self, model: Model, bars: Arc<BarPreflight>) -> Self {
        Self {
            target: Target::Detached(model, bars),
            probe: AtomicU8::new(0),
            ..*self
        }
    }
    pub fn rollback_decoder(&self, model: &Model) -> Result<Option<Arc<dyn VmStateCodec>>> {
        let Model::Xhci(identity) = model else {
            return Ok(None);
        };
        // The same disposable controller must see all three loads. Once
        // present, UAC stream owners can only migrate to the same class/port.
        let ram = Arc::new(GuestMemoryManager::empty(MemoryLayout::macos_q35())?);
        let hc = detached_xhci(identity.get(), self.gsi, ram)?;
        Ok(Some(Arc::new(Self::new(
            Arc::new(hc),
            self.slot,
            self.gsi,
            true,
            false,
        ))))
    }
}

impl VmStateCodec for EndpointState {
    fn device_kind(&self) -> &'static str {
        self.kind
    }
    fn instance_id(&self) -> String {
        format!("00:{:02x}.0-gsi{}", self.slot as u8, self.gsi)
    }
    fn state_version(&self) -> u32 {
        self.version
    }
    fn check_save_ready(&self) -> Result<()> {
        match &self.target {
            Target::Live(c) => c.check_save_ready(),
            Target::Detached(..) => Ok(()),
        }
    }
    fn quiesce(&self) -> Result<()> {
        match &self.target {
            Target::Live(c) => c.quiesce(),
            Target::Detached(..) => Ok(()),
        }
    }
    fn resume(&self) -> Result<()> {
        match &self.target {
            Target::Live(c) => c.resume(),
            Target::Detached(..) => Ok(()),
        }
    }
    fn save_to(&self, w: &mut dyn Write) -> Result<()> {
        let Target::Live(ctrl) = &self.target else {
            return Err(state("detached PCI decoder cannot save"));
        };
        w.write_all(&[self.probe.load(Relaxed)]).map_err(state)?;
        ctrl.save_to(w)
    }
    fn load_from(&self, version: u32, r: &mut dyn Read) -> Result<()> {
        let [probe] = bytes(r)?;
        if version != self.version || probe & !self.mask != 0 {
            return Err(state("invalid PCI endpoint version or BAR probe"));
        }
        match &self.target {
            Target::Live(ctrl) => ctrl.load_from(version, r)?,
            Target::Detached(model, bars) => model.clone().decode(self, r, bars)?,
        }
        self.probe.store(probe, Relaxed);
        Ok(())
    }
}

// Only initialization and quiesce callbacks are legal during preflight.
struct Geometry(BlockCaps);
impl BlockBackend for Geometry {
    fn caps(&self) -> BlockCaps {
        self.0
    }
    fn flush(&self) -> Result<()> {
        Ok(())
    } // No cache or backing file to flush.
    fn read_at(&self, _: u64, _: &mut [u8]) -> Result<()> {
        Err(state("PCI preflight disk read"))
    }
    fn write_at(&self, _: u64, _: &[u8]) -> Result<()> {
        Err(state("PCI preflight disk write"))
    }
    fn discard(&self, _: u64, _: u64) -> Result<()> {
        Err(state("PCI preflight discard"))
    }
}
struct DetachedVsock(u64);
impl VsockBackend for DetachedVsock {
    fn guest_cid(&self) -> u64 {
        self.0
    }
    fn reset(&self) -> Result<()> {
        Ok(())
    }
    fn send_packet(&self, _: VsockPacket) -> Result<()> {
        Err(state("PCI preflight vsock TX"))
    }
    fn recv_packet(&self) -> Result<Option<VsockPacket>> {
        Err(state("PCI preflight vsock RX"))
    }
}
struct Isolated;
impl fyrun_devices::pc::VirtualClock for Isolated {
    fn now_ns(&self) -> u64 {
        0
    }
}
impl IrqSink for Isolated {
    fn set_gsi_level(&self, _: u32, _: bool) -> Result<()> {
        Err(state("PCI preflight INTx"))
    }
    fn signal_msi(&self, _: MsiMessage) -> Result<()> {
        Err(state("PCI preflight MSI"))
    }
}
impl RngBackend for Isolated {
    fn fill(&mut self, _: &mut [u8]) -> Result<()> {
        Err(state("PCI preflight entropy request"))
    }
}
impl NetBackend for Isolated {
    fn link_up(&self) -> Result<bool> {
        Ok(false)
    }
    fn set_mac(&self, _: [u8; 6]) -> Result<()> {
        Ok(())
    }
    fn send(&self, _: &[u8]) -> Result<SendOutcome> {
        Err(state("PCI preflight TX"))
    }
    fn receive(&self) -> Result<Option<Vec<u8>>> {
        Err(state("PCI preflight RX"))
    }
}
struct Stream(AudioDirection);
impl AudioBackend for Stream {
    fn direction(&self) -> AudioDirection {
        self.0
    }
    fn open_stream(&self, _: AudioFormat) -> Result<()> {
        Err(state("PCI preflight stream open"))
    }
    fn close_stream(&self) -> Result<()> {
        Err(state("PCI preflight stream close"))
    }
    fn read_frames(&self, _: &mut [u8]) -> Result<usize> {
        Err(state("PCI preflight capture"))
    }
    fn write_frames(&self, _: &[u8]) -> Result<usize> {
        Err(state("PCI preflight playback"))
    }
}
