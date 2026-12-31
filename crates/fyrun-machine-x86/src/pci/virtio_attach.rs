use crate::{
    HostAudioBackend, HostNetBackend, HostRngBackend, Machine, Result, device,
    gpu::preflight::GpuModel, pci::endpoint_state::Model,
};
use fyrun_devices::{
    PciSlot,
    virtio::{
        FramePublisher, GpuDisplay, GpuDisplayConfig, RngBackend, Soft2dBackend, VirtioGpuBackend,
        VirtioInput, VirtioInputInjector, VirtioPci,
    },
};
use fyrun_host::net::HostNet;
use fyrun_types::{AudioDirection, VsockBackend, VsockPacket};
use std::sync::Arc;

// The PCI device and detached decoder must see the same CID even if a host
// implementation consults mutable configuration in guest_cid().
struct FrozenCid(u64, Arc<dyn VsockBackend>);
impl VsockBackend for FrozenCid {
    fn guest_cid(&self) -> u64 {
        self.0
    }
    fn reset(&self) -> Result<()> {
        self.1.reset()
    }
    fn send_packet(&self, p: VsockPacket) -> Result<()> {
        self.1.send_packet(p)
    }
    fn recv_packet(&self) -> Result<Option<VsockPacket>> {
        self.1.recv_packet()
    }
}

impl Machine {
    /// Like other PCI handles, use the returned controller for observation.
    /// Program BARs through the machine, so its bus stays synchronized.
    pub fn attach_virtio_gpu(&mut self, config: GpuDisplayConfig) -> Result<Arc<VirtioPci>> {
        self.attach_virtio_gpu_with_backend(config, move |frames| {
            Ok(Box::new(Soft2dBackend::new(config, frames)?))
        })
    }
    /// Each invocation must return an independent instance. Restore constructs
    /// a disposable decoder on a separate GPU worker before touching live state.
    pub fn attach_virtio_gpu_with_backend(
        &mut self,
        config: GpuDisplayConfig,
        make: impl Fn(FramePublisher) -> Result<Box<dyn VirtioGpuBackend>> + Send + Sync + 'static,
    ) -> Result<Arc<VirtioPci>> {
        self.idle()?;
        let slot = PciSlot::VirtioGpu;
        self.pci.ensure_free(slot)?;
        let (gsi, irq) = self.pci_irq(slot, 0)?;
        let model = GpuModel {
            config,
            make: Arc::new(make),
            ranges: self.topology.plan().ranges.clone().into(),
        };
        let factory = model.make.clone();
        let ctrl =
            VirtioPci::gpu_with_backend(self.dma_memory(), irq, gsi, config, move |frames| {
                factory(frames)
            })?;
        let ctrl = self.install_virtio(gsi, ctrl, Model::Gpu(model))?;
        self.endpoints.gpu = Some(ctrl.clone());
        Ok(ctrl)
    }
    pub fn gpu_display(&self, index: u32) -> Result<GpuDisplay> {
        if let Some(gpu) = &self.endpoints.gpu {
            return gpu.gpu_display(index);
        }
        let dev = self
            .native_device()
            .ok_or_else(|| device("GPU display not attached"))?;
        crate::control::display::native_frame(&dev, index)
    }
    pub fn attach_virtio_input(&mut self, kind: VirtioInput) -> Result<VirtioInputInjector> {
        self.idle()?;
        let slot = match kind {
            VirtioInput::Keyboard => PciSlot::VirtioInputKeyboard,
            VirtioInput::Tablet => PciSlot::VirtioInputTablet,
        };
        self.pci.ensure_free(slot)?;
        let (gsi, irq) = self.pci_irq(slot, 0)?;
        let ctrl = VirtioPci::input(self.dma_memory(), irq, gsi, kind);
        let handle = self
            .install_virtio(gsi, ctrl, Model::Input(kind))?
            .injector();
        match kind {
            VirtioInput::Keyboard => self.endpoints.keyboard = Some(handle.clone()),
            VirtioInput::Tablet => self.endpoints.tablet = Some(handle.clone()),
        }
        Ok(handle)
    }
    pub fn attach_virtio_keyboard(&mut self) -> Result<VirtioInputInjector> {
        self.attach_virtio_input(VirtioInput::Keyboard)
    }
    pub fn attach_virtio_tablet(&mut self) -> Result<VirtioInputInjector> {
        self.attach_virtio_input(VirtioInput::Tablet)
    }
    pub fn attach_virtio_rng(
        &mut self,
        backend: impl RngBackend + 'static,
    ) -> Result<Arc<VirtioPci>> {
        self.idle()?;
        let slot = PciSlot::VirtioRng;
        self.pci.ensure_free(slot)?;
        let (gsi, irq) = self.pci_irq(slot, 0)?;
        let ctrl = VirtioPci::rng(self.dma_memory(), irq, gsi, backend);
        self.install_virtio(gsi, ctrl, Model::Rng)
    }
    pub fn attach_virtio_vsock(
        &mut self,
        backend: Arc<dyn VsockBackend>,
    ) -> Result<Arc<VirtioPci>> {
        self.idle()?;
        let slot = PciSlot::VirtioVsock;
        self.pci.ensure_free(slot)?;
        let (gsi, irq) = self.pci_irq(slot, 0)?;
        let cid = backend.guest_cid();
        let ctrl = VirtioPci::vsock(
            self.dma_memory(),
            irq,
            gsi,
            Arc::new(FrozenCid(cid, backend)),
        )?;
        self.install_virtio(gsi, ctrl, Model::Vsock(cid))
    }
    pub fn attach_host_rng(&mut self) -> Result<Arc<VirtioPci>> {
        self.attach_virtio_rng(HostRngBackend)
    }
    pub fn attach_host_net(&mut self, net: HostNet, mac: [u8; 6]) -> Result<Arc<VirtioPci>> {
        self.idle()?;
        self.pci.ensure_free(PciSlot::VirtioNet)?;
        let backend = Arc::new(HostNetBackend::new(net));
        let ctrl = self.attach_virtio_net(backend.clone(), mac)?;
        self.endpoints.net = Some(backend);
        Ok(ctrl)
    }
    pub fn attach_host_audio(&mut self, direction: AudioDirection) -> Result<Arc<VirtioPci>> {
        self.idle()?;
        self.attach_virtio_sound(Arc::new(HostAudioBackend::new(direction)?))
    }
}

/// Chain optional endpoints onto any stopped machine, including WHP machines.
/// On error the partially assembled machine and its workers are dropped.
pub struct MachineBuilder(Machine);
impl MachineBuilder {
    pub fn new(machine: Machine) -> Self {
        Self(machine)
    }
    pub fn virtio_gpu(mut self, config: GpuDisplayConfig) -> Result<Self> {
        self.0.attach_virtio_gpu(config)?;
        Ok(self)
    }
    pub fn virtio_input(mut self, kind: VirtioInput) -> Result<Self> {
        self.0.attach_virtio_input(kind)?;
        Ok(self)
    }
    pub fn virtio_rng(mut self, backend: impl RngBackend + 'static) -> Result<Self> {
        self.0.attach_virtio_rng(backend)?;
        Ok(self)
    }
    pub fn virtio_vsock(mut self, backend: Arc<dyn VsockBackend>) -> Result<Self> {
        self.0.attach_virtio_vsock(backend)?;
        Ok(self)
    }
    pub fn plugin(mut self, spec: crate::PluginSpec) -> Result<Self> {
        self.0.attach_plugin(spec)?;
        Ok(self)
    }
    pub fn host_net(mut self, net: HostNet, mac: [u8; 6]) -> Result<Self> {
        self.0.attach_host_net(net, mac)?;
        Ok(self)
    }
    pub fn host_audio(mut self, direction: AudioDirection) -> Result<Self> {
        self.0.attach_host_audio(direction)?;
        Ok(self)
    }
    pub fn wireless(
        mut self,
        peer: fyrun_host::wireless::WirelessBusPeer,
        station: Option<HostNet>,
    ) -> Result<Self> {
        self.0.attach_wireless(peer, station)?;
        Ok(self)
    }
    pub fn build(self) -> Machine {
        self.0
    }
}
