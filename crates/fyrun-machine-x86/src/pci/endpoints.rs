//! Q35 endpoints with BAR0 and an optional VirtIO-FS shared memory BAR.
//! The adapter owns routing, including sizing probes invisible to DMA engines.
use crate::{
    BarMapper, Machine, PciFunction, Result, invalid,
    pci::endpoint_state::{EndpointState, Model},
    vmstate::state,
};
use fyrun_core::bus::BusRegionId;
use fyrun_devices::{
    PciSlot,
    nvme::{NVME_BAR0_SIZE, NvmeController},
    pc::hda::{BAR_SIZE as HDA_BAR_SIZE, HdaController},
    usb::{XHCI_BAR0_SIZE, XhciController},
    virtio::{BAR_SIZE, NetBackend, VirtioPci},
};
use fyrun_types::{
    AudioBackend, AudioDirection, BlockBackend, BusAccessResult as Access, Gpa, IrqSink,
    MmioHandler, VmStateCodec, VmmError,
};
use std::sync::{Arc, atomic::Ordering::Relaxed};

pub(crate) trait Controller: MmioHandler + VmStateCodec + 'static {
    const SIZE: u64;
    const WIDE: bool;
    fn read(&self, off: u16, width: u8) -> Result<u32>;
    fn write(&self, off: u16, width: u8, val: u32) -> Result<()>;
}

macro_rules! controller {
    ($ty:ty, $size:expr, $wide:expr) => {
        impl Controller for $ty {
            const SIZE: u64 = $size;
            const WIDE: bool = $wide;
            fn read(&self, off: u16, width: u8) -> Result<u32> {
                self.config_read(off, width)
            }
            fn write(&self, off: u16, width: u8, val: u32) -> Result<()> {
                self.config_write(off, width, val)
            }
        }
    };
}
controller!(NvmeController, NVME_BAR0_SIZE, true);
controller!(XhciController, XHCI_BAR0_SIZE, true);
controller!(HdaController, HDA_BAR_SIZE, true);
controller!(VirtioPci, BAR_SIZE, false);
controller!(
    fyrun_devices::wireless::ReimsWlan,
    fyrun_devices::wireless::BAR_SIZE,
    false
);

#[derive(Default, Clone, Copy)]
struct Decode {
    base: u64,
    shared: u64,
    enabled: bool,
}
impl Decode {
    fn target(self) -> Option<Gpa> {
        (self.enabled && self.base != 0).then_some(Gpa(self.base))
    }
    fn shared_target(self) -> Option<Gpa> {
        (self.enabled && self.shared != 0).then_some(Gpa(self.shared))
    }
    fn update<C: Controller>(&mut self, off: u16, width: usize, value: u32, dax: Option<u64>) {
        if off == 4 {
            self.enabled = value & 2 != 0;
            return;
        }
        let (base, start, size) = match (off, dax) {
            (16..=19, _) => (&mut self.base, 16, C::SIZE),
            (20..=23, _) if C::WIDE => (&mut self.base, 16, C::SIZE),
            (32..=39, Some(size)) => (&mut self.shared, 32, size),
            _ => return,
        };
        let shift = (off - start) * 8;
        let mask = ((1u64 << (width * 8)) - 1) << shift;
        *base = ((*base & !mask) | (u64::from(value) << shift & mask)) & !(size - 1);
    }
}
struct Endpoint<C> {
    ctrl: Arc<C>,
    model: Model,
    state: Arc<EndpointState>,
    region: Option<BusRegionId>,
    dax: Option<crate::DaxWindow>,
    shared_region: Option<BusRegionId>,
    // Track accepted writes even if an xHCI callback queues them behind a DMA.
    decode: Decode,
}
impl<C: Controller> Endpoint<C> {
    fn probe_bit(&self, off: u16) -> u8 {
        match off & !3 {
            16 => 1,
            20 if C::WIDE => 2,
            32 if self.dax.is_some() => 4,
            36 if self.dax.is_some() => 8,
            _ => 0,
        }
    }
    fn map(&mut self, bars: &BarMapper<'_>, next: Decode) -> Result<Access> {
        let primary = self.decode.target() != next.target();
        if primary
            && bars.set(&mut self.region, next.target(), C::SIZE, self.ctrl.clone())?
                != Access::Handled
        {
            return Ok(Access::Fault);
        }
        if let Some(window) = &self.dax
            && self.decode.shared_target() != next.shared_target()
        {
            let result = bars.set(
                &mut self.shared_region,
                next.shared_target(),
                window.size,
                window.mapping.clone(),
            );
            if !matches!(result, Ok(Access::Handled)) {
                // One command-register write can enable both windows.
                if primary
                    && bars.set(
                        &mut self.region,
                        self.decode.target(),
                        C::SIZE,
                        self.ctrl.clone(),
                    )? != Access::Handled
                {
                    return Err(state("cannot undo PCI BAR0 mapping"));
                }
                return result;
            }
        }
        self.decode = next;
        Ok(Access::Handled)
    }
}
impl<C: Controller> PciFunction for Endpoint<C> {
    fn config_read(&self, off: u16, len: usize) -> Result<u32> {
        if matches!(self.model, Model::Wlan(..)) && off & !3 == 0x3c {
            return Ok(0x110 >> ((off & 3) * 8));
        }
        let bit = self.probe_bit(off);
        if self.state.probe.load(Relaxed) & bit != 0 {
            let mask = match (bit, &self.dax) {
                (4, Some(w)) => w.size.wrapping_neg() as u32 | 12,
                (8, Some(w)) => (w.size.wrapping_neg() >> 32) as u32,
                (1, _) => (C::SIZE as u32).wrapping_neg() | if C::WIDE { 4 } else { 0 },
                _ => u32::MAX,
            };
            return Ok(mask >> (8 * (off & 3)));
        }
        self.ctrl.read(off, len as u8)
    }
    fn config_write(
        &mut self,
        bars: &BarMapper<'_>,
        off: u16,
        len: usize,
        value: u32,
    ) -> Result<Access> {
        let bit = self.probe_bit(off);
        if bit != 0 && len == 4 && value == u32::MAX {
            self.state.probe.fetch_or(bit, Relaxed);
            return Ok(Access::Handled);
        }
        let mut next = self.decode;
        next.update::<C>(off, len, value, self.dax.as_ref().map(|w| w.size));
        if self.map(bars, next)? != Access::Handled {
            return Ok(Access::Fault);
        }
        self.state.probe.fetch_and(!bit, Relaxed);
        // Controllers latch config before servicing DMA and IRQs. The IRQ sink
        // preserves fatal host errors even for a guest access that faults.
        match self.ctrl.write(off, len as u8, value) {
            Ok(()) => Ok(Access::Handled),
            Err(VmmError::MemoryMap(_)) => Ok(Access::Fault),
            Err(e) => Err(e),
        }
    }
    fn codec(&self) -> Option<Arc<dyn VmStateCodec>> {
        Some(self.state.clone())
    }
    fn staging_with_bars(&self, bars: Arc<crate::BarPreflight>) -> Option<Arc<dyn VmStateCodec>> {
        Some(Arc::new(self.state.detached(self.model.clone(), bars)))
    }
    fn rollback_decoder(&self) -> Result<Option<Arc<dyn VmStateCodec>>> {
        self.state.rollback_decoder(&self.model)
    }
    fn unmap_bars(&mut self, bars: &BarMapper<'_>) -> Result<()> {
        if self.map(bars, Decode::default())? != Access::Handled {
            return Err(state("cannot release PCI BAR"));
        }
        Ok(())
    }
    fn sync_bars(&mut self, bars: &BarMapper<'_>) -> Result<()> {
        let mut next = Decode::default();
        let dax = self.dax.as_ref().map(|w| w.size);
        let offsets: &[u16] = if dax.is_some() {
            &[4, 16, 32, 36]
        } else {
            &[4, 16, 20]
        };
        for &off in offsets {
            next.update::<C>(off, 4, self.ctrl.read(off, 4)?, dax);
        }
        if self.map(bars, next)? != Access::Handled {
            return Err(state(format!(
                "invalid or overlapping {} BARs at {:#x}, {:#x}",
                self.ctrl.device_kind(),
                next.base,
                next.shared
            )));
        }
        Ok(())
    }
}

impl Machine {
    fn install_endpoint<C: Controller>(
        &mut self,
        slot: PciSlot,
        gsi: u32,
        ctrl: C,
        model: Model,
    ) -> Result<Arc<C>> {
        self.install_shared_endpoint(slot, gsi, Arc::new(ctrl), model)
    }
    pub(crate) fn install_shared_endpoint<C: Controller>(
        &mut self,
        slot: PciSlot,
        gsi: u32,
        ctrl: Arc<C>,
        model: Model,
    ) -> Result<Arc<C>> {
        self.install_with_window(slot, gsi, ctrl, model, None)
    }
    fn install_with_window<C: Controller>(
        &mut self,
        slot: PciSlot,
        gsi: u32,
        ctrl: Arc<C>,
        model: Model,
        dax: Option<crate::DaxWindow>,
    ) -> Result<Arc<C>> {
        self.register_pci(
            slot,
            Endpoint {
                state: Arc::new(EndpointState::new(
                    ctrl.clone(),
                    slot,
                    gsi,
                    C::WIDE,
                    dax.is_some(),
                )),
                dax,
                shared_region: None,
                ctrl: ctrl.clone(),
                region: None,
                model,
                decode: Decode::default(),
            },
        )?;
        Ok(ctrl)
    }
    pub(crate) fn install_nvme(
        &mut self,
        slot: PciSlot,
        block: Arc<dyn BlockBackend>,
        irq: Arc<dyn IrqSink>,
        gsi: u32,
    ) -> Result<()> {
        let model = Model::Nvme(block.caps());
        let writable = (!block.caps().read_only).then(|| block.clone());
        let ctrl = NvmeController::new(self.dma_memory(), block, irq, gsi)?.for_slot(slot)?;
        let ctrl = self.install_endpoint(slot, gsi, ctrl, model)?;
        if let Some(disk) = writable {
            self.writable_disks
                .push((format!("nvme-slot{}", slot as u8), disk));
            self.writable_disks.sort_by(|a, b| a.0.cmp(&b.0));
        }
        self.endpoints.nvme.push(ctrl);
        Ok(())
    }
    /// Host HID input uses key(8, ..) and pointer(9, ..). Route PCI writes
    /// through the machine bus, never directly through the returned handle.
    pub fn attach_xhci(&mut self) -> Result<Arc<XhciController>> {
        self.install_xhci(|_| Ok(()))
    }
    pub(crate) fn install_xhci(
        &mut self,
        attach: impl FnOnce(&XhciController) -> Result<()>,
    ) -> Result<Arc<XhciController>> {
        self.idle()?;
        let slot = PciSlot::Xhci;
        self.pci.ensure_free(slot)?;
        let (gsi, irq) = self.pci_irq(slot, 0)?;
        let ctrl = XhciController::new(self.dma_memory(), irq, gsi);
        ctrl.attach_keyboard(8)?;
        ctrl.attach_tablet(9)?;
        // A failing first hotplug must not publish a PCI function.
        attach(&ctrl)?;
        let ctrl = self.install_endpoint(slot, gsi, ctrl, Model::Xhci(self.bt_identity.clone()))?;
        self.endpoints.xhci = Some(ctrl.clone());
        Ok(ctrl)
    }
    pub(crate) fn install_virtio(
        &mut self,
        gsi: u32,
        ctrl: VirtioPci,
        model: Model,
    ) -> Result<Arc<VirtioPci>> {
        self.install_virtio_window(gsi, ctrl, model, None)
    }
    pub(crate) fn install_virtio_window(
        &mut self,
        gsi: u32,
        ctrl: VirtioPci,
        model: Model,
        dax: Option<crate::DaxWindow>,
    ) -> Result<Arc<VirtioPci>> {
        let ctrl = self.install_with_window(ctrl.slot(), gsi, Arc::new(ctrl), model, dax)?;
        self.endpoints.virtio.push(ctrl.clone());
        Ok(ctrl)
    }
    /// The running machine retries nonblocking I/O. Host readiness can also trigger poll.
    pub fn attach_virtio_net(
        &mut self,
        backend: Arc<dyn NetBackend>,
        mac: [u8; 6],
    ) -> Result<Arc<VirtioPci>> {
        self.idle()?;
        let slot = PciSlot::VirtioNet;
        self.pci.ensure_free(slot)?;
        let (gsi, irq) = self.pci_irq(slot, 0)?;
        let ctrl = VirtioPci::net(self.dma_memory(), irq, gsi, backend, mac)?;
        self.install_virtio(gsi, ctrl, Model::Net(mac))
    }
    /// Independent firmware playback. Never share a stream with the OS driver.
    pub fn attach_hda(&mut self, output: Option<Arc<dyn AudioBackend>>) -> Result<()> {
        self.idle()?;
        let slot = PciSlot::Ich9Hda;
        self.pci.ensure_free(slot)?;
        let (gsi, irq) = self.pci_irq(slot, 0)?;
        let ctrl = HdaController::new(
            self.dma_memory(),
            irq,
            gsi,
            self.platform.clock.clone(),
            output,
        )?;
        self.endpoints.hda = Some(self.install_endpoint(slot, gsi, ctrl, Model::Hda)?);
        Ok(())
    }
    /// Attach one stream per direction. The backend determines the slot.
    pub fn attach_virtio_sound(
        &mut self,
        backend: Arc<dyn AudioBackend>,
    ) -> Result<Arc<VirtioPci>> {
        self.idle()?;
        let dir = backend.direction();
        let slot = match dir {
            AudioDirection::Output => PciSlot::VirtioSoundOut,
            AudioDirection::Input => PciSlot::VirtioSoundIn,
        };
        let (gsi, irq) = self.pci_irq(slot, 0)?;
        let ctrl = VirtioPci::sound(self.dma_memory(), irq, gsi, backend);
        if ctrl.slot() != slot {
            return Err(invalid("audio backend changed direction"));
        }
        self.install_virtio(gsi, ctrl, Model::Sound(dir))
    }
    pub fn attach_virtio_blk(
        &mut self,
        backend: Arc<dyn BlockBackend>,
        id: [u8; 20],
    ) -> Result<Arc<VirtioPci>> {
        self.attach_virtio_blk_at(PciSlot::VirtioBlk, backend, id)
    }
    pub fn attach_virtio_blk_at(
        &mut self,
        slot: PciSlot,
        backend: Arc<dyn BlockBackend>,
        id: [u8; 20],
    ) -> Result<Arc<VirtioPci>> {
        self.idle()?;
        self.pci.ensure_free(slot)?;
        let (gsi, irq) = self.pci_irq(slot, 0)?;
        let model = Model::Block(backend.caps(), id);
        let writable = (!backend.caps().read_only).then(|| backend.clone());
        let ctrl = VirtioPci::block_at(slot, self.dma_memory(), irq, gsi, backend, id)?;
        let ctrl = self.install_virtio(gsi, ctrl, model)?;
        if let Some(disk) = writable {
            self.writable_disks
                .push((format!("virtio-blk-slot{}", slot as u8), disk));
            self.writable_disks.sort_by(|a, b| a.0.cmp(&b.0));
        }
        Ok(ctrl)
    }
}
