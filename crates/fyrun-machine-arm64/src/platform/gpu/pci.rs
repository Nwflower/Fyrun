//! Live `fyrun-gpu-reims::ReimsGpu` PCIe transport endpoint wired into the ARM64 `vmapple` machine.
use crate::platform::hv_adapter::Arm64HypervisorVm;
use crate::platform::irq::pci_requester_id;
use crate::platform::ram::RAM_IMPORT_FALLBACK_HINT;
use crate::platform::{NativeArm64GpuLibrary, NativeArm64ReimsGpuBackend, pcie::PciHost};
use fyrun_core::bus::DeviceBus;
use fyrun_gpu_reims::{BackendFactory, DoorbellOptions, MockReimsGpuBackend, ReimsGpu};
use fyrun_memory::GuestMemoryManager;
use fyrun_types::{
    DisplayMode, GuestArch, IrqSink, ReimsGpuConfig, VmStateCodec, VmapplePlatformConfig, VmmError,
};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};

pub struct ReimsGpuEndpoint {
    gpu: Arc<ReimsGpu>,
    irq: Arc<dyn IrqSink>,
    mock: Option<Arc<MockReimsGpuBackend>>,
    // Keep only a weak reference so `ReimsGpu::close` releases the native GPU handle
    // immediately before machine and guest RAM teardown.
    native: Option<Weak<NativeArm64ReimsGpuBackend>>,
    quiesced: AtomicBool,
}

impl ReimsGpuEndpoint {
    /// Creates a live `ReimsGpu` backed by `MockReimsGpuBackend` with MSI-X routed into `GicV3`.
    pub fn new_mock(
        slot: u8,
        bus: Arc<DeviceBus>,
        mem: Arc<GuestMemoryManager>,
        pci: &PciHost,
        platform: &VmapplePlatformConfig,
    ) -> Result<Self, VmmError> {
        let captured: Arc<OnceLock<Arc<MockReimsGpuBackend>>> = Arc::new(OnceLock::new());
        let captured_clone = captured.clone();
        let pool = (platform.pool_room_base, platform.pool_room_size);
        let factory: BackendFactory = Box::new(move |host| {
            let backend = Arc::new(MockReimsGpuBackend::new(host, false, pool)?);
            captured_clone
                .set(backend.clone())
                .map_err(|_| VmmError::Device("GPU mock backend already initialized".into()))?;
            Ok(backend)
        });
        let mut endpoint = Self::with_factory(slot, bus, mem, pci, platform, factory)?;
        endpoint.mock = captured.get().cloned();
        Ok(endpoint)
    }

    /// Creates a live `ReimsGpu` backed by an injectable custom `BackendFactory`.
    pub fn with_factory(
        slot: u8,
        bus: Arc<DeviceBus>,
        mem: Arc<GuestMemoryManager>,
        pci: &PciHost,
        platform: &VmapplePlatformConfig,
        factory: BackendFactory,
    ) -> Result<Self, VmmError> {
        Self::build_gpu(slot, bus, mem, pci, Self::config(platform), factory)
    }

    pub fn new_native(
        slot: u8,
        bus: Arc<DeviceBus>,
        mem: Arc<GuestMemoryManager>,
        pci: &PciHost,
        platform: &VmapplePlatformConfig,
        library: NativeArm64GpuLibrary,
    ) -> Result<Self, VmmError> {
        let mut config = Self::config(platform);
        if config.pool_size == 0 {
            config.pool_base = fyrun_types::Gpa(0);
        } else if config.pool_base.0 < platform.ram_base.0.saturating_add(platform.ram_size) {
            return Err(VmmError::InvalidConfig(
                "native GPU pool must start after RAM".into(),
            ));
        }
        if let Some((width, height)) = library.display {
            config.displays[0] = DisplayMode {
                width,
                height,
                refresh_hz: 60,
            };
        }
        config.enable_dirty_scanout_watch = true;
        config.enable_route_doorbell = true;
        let import_guest_ram = library.import_guest_ram;
        let ram = if import_guest_ram {
            let ram_len = usize::try_from(platform.ram_size)
                .map_err(|_| VmmError::InvalidConfig("ram_size exceeds host usize".into()))?;
            let lease = mem.acquire_lease(platform.ram_base, ram_len)?;
            #[cfg(any(all(windows, target_arch = "x86_64"), target_os = "linux"))]
            if matches!(
                lease.host_region_kind(),
                fyrun_types::HostRegionKind::Anonymous
            ) {
                return Err(VmmError::MemoryMap(format!(
                    "ARM64 native GPU RAM import requires shared section backing; {RAM_IMPORT_FALLBACK_HINT}"
                )));
            }
            Some(lease)
        } else {
            None
        };
        let captured: Arc<OnceLock<Arc<NativeArm64ReimsGpuBackend>>> = Arc::new(OnceLock::new());
        let factory = library.factory(config.clone(), ram, Some(captured.clone()));
        let mut endpoint =
            Self::build_gpu(slot, bus, mem, pci, config, factory).map_err(|err| {
                if import_guest_ram {
                    append_ram_import_hint(err)
                } else {
                    err
                }
            })?;
        endpoint.native = captured.get().map(Arc::downgrade);
        Ok(endpoint)
    }

    fn config(platform: &VmapplePlatformConfig) -> ReimsGpuConfig {
        ReimsGpuConfig {
            guest_arch: GuestArch::Arm64,
            displays: vec![DisplayMode {
                width: 1280,
                height: 720,
                refresh_hz: 60,
            }],
            pool_base: platform.pool_room_base,
            pool_size: platform.pool_room_size,
            enable_dirty_scanout_watch: false,
            enable_route_doorbell: false,
        }
    }

    fn build_gpu(
        slot: u8,
        bus: Arc<DeviceBus>,
        mem: Arc<GuestMemoryManager>,
        pci: &PciHost,
        config: ReimsGpuConfig,
        factory: BackendFactory,
    ) -> Result<Self, VmmError> {
        let hv = Arm64HypervisorVm::new(pci.gic().clone(), pci_requester_id(slot, 0));
        let irq = pci.intx_sink(slot);
        let gpu = ReimsGpu::create(
            format!("00:{slot:02x}.0"),
            config,
            fyrun_gpu_reims::ReimsGpuResources {
                bus,
                mem,
                hv,
                irq: irq.clone(),
                bells: DoorbellOptions::default(),
                factory,
            },
            Default::default(),
        )?;
        Ok(Self {
            gpu,
            irq,
            mock: None,
            native: None,
            quiesced: AtomicBool::new(false),
        })
    }

    /// The PCI interrupt route shared with the transport.
    pub fn irq_sink(&self) -> &Arc<dyn IrqSink> {
        &self.irq
    }

    pub fn transport(&self) -> &Arc<ReimsGpu> {
        &self.gpu
    }

    pub fn mock_backend(&self) -> Option<&Arc<MockReimsGpuBackend>> {
        self.mock.as_ref()
    }

    pub fn native_display(
        &self,
        index: u32,
    ) -> Option<Result<fyrun_devices::virtio::GpuDisplay, VmmError>> {
        let native = self.native.as_ref()?.upgrade()?;
        Some(
            native
                .read_display_frame(index)
                .map(|frame| fyrun_devices::virtio::GpuDisplay {
                    width: frame.width,
                    height: frame.height,
                    active: true,
                    frame_count: frame.frame_count,
                    rgba: frame.rgba.into(),
                    cursor: Default::default(),
                }),
        )
    }

    pub(crate) fn is_quiesced(&self) -> bool {
        self.quiesced.load(Ordering::Acquire)
    }

    pub(crate) fn config_read(&self, offset: u16, width: usize) -> Result<u32, VmmError> {
        self.gpu.config_read(offset, width)
    }

    pub(crate) fn config_write(
        &self,
        offset: u16,
        width: usize,
        value: u32,
    ) -> Result<(), VmmError> {
        self.gpu.config_write(offset, width, value)
    }
}

fn append_ram_import_hint(err: VmmError) -> VmmError {
    let attach = |msg: String| {
        if msg.contains("--reims-gpu-ram-import off") {
            msg
        } else {
            format!("{msg}; {RAM_IMPORT_FALLBACK_HINT}")
        }
    };
    match err {
        VmmError::Device(msg) => VmmError::Device(attach(msg)),
        VmmError::MemoryMap(msg) => VmmError::MemoryMap(attach(msg)),
        VmmError::InvalidConfig(msg) => VmmError::InvalidConfig(attach(msg)),
        other => VmmError::Device(attach(other.to_string())),
    }
}

impl VmStateCodec for ReimsGpuEndpoint {
    fn device_kind(&self) -> &'static str {
        self.gpu.device_kind()
    }
    fn instance_id(&self) -> String {
        self.gpu.instance_id()
    }
    fn state_version(&self) -> u32 {
        self.gpu.state_version()
    }
    fn check_save_ready(&self) -> Result<(), VmmError> {
        self.gpu.check_save_ready()
    }
    fn quiesce(&self) -> Result<(), VmmError> {
        self.gpu.quiesce()?;
        self.quiesced.store(true, Ordering::Release);
        Ok(())
    }
    fn resume(&self) -> Result<(), VmmError> {
        self.gpu.resume()?;
        self.quiesced.store(false, Ordering::Release);
        Ok(())
    }
    fn save_to(&self, writer: &mut dyn Write) -> Result<(), VmmError> {
        self.gpu.save_to(writer)
    }
    fn load_from(&self, version: u32, reader: &mut dyn Read) -> Result<(), VmmError> {
        self.gpu.load_from(version, reader)
    }
}
