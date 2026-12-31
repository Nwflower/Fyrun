use fyrun_core::bus::DeviceBus;
use fyrun_gpu_reims::*;
use fyrun_hypervisor::{HypervisorVm, VcpuHandle};
use fyrun_memory::GuestMemoryManager;
use fyrun_types::*;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

pub const REG: u64 = 0xd000_0000;
pub const PAGES: u64 = 0xd040_0000;
pub const REGION: u64 = 0x4000_0000;
pub const SCAN: u64 = 0xc000_0000;
pub const POOL: Gpa = Gpa(0xa_0000_0000);
pub const LEN: usize = 65536;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Call {
    Map(Gpa, MappingToken, bool),
    Unmap(MappingToken),
    Prefault(MappingToken, u64),
    Dirty(MappingToken, u64, u64),
    Bell(DoorbellMatch, NotifierHandle),
    Off(DoorbellToken),
    Msi(MsiMessage),
}

#[derive(Default)]
pub struct FakeHv {
    pub unique: bool,
    pub refuse: AtomicBool,
    pub fail_map: AtomicBool,
    pub fail_unmap: AtomicBool,
    pub fail_query: AtomicBool,
    pub fail_bind: AtomicBool,
    pub fail_unbind: AtomicBool,
    pub no_dirty: bool,
    pub no_prefault: AtomicBool,
    pub nested: Mutex<Option<ScanoutSpan>>,
    pub on_query: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub on_msi: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub mock: OnceLock<Weak<MockReimsGpuBackend>>,
    next: AtomicU64,
    log: Mutex<Vec<Call>>,
    pub bells: Mutex<HashMap<DoorbellToken, DoorbellMatch>>,
    pub pages: Mutex<HashSet<(MappingToken, u64)>>,
    pub maps: Mutex<HashMap<MappingToken, Gpa>>,
}

impl FakeHv {
    fn id(&self) -> u64 {
        self.next.fetch_add(1, Ordering::SeqCst)
    }
    fn log(&self, c: Call) {
        self.log.lock().unwrap().push(c);
    }
    pub fn calls(&self) -> Vec<Call> {
        self.log.lock().unwrap().clone()
    }
    pub fn token(&self, base: u64) -> MappingToken {
        *self
            .maps
            .lock()
            .unwrap()
            .iter()
            .find(|(_, g)| **g == Gpa(base))
            .unwrap()
            .0
    }
    pub fn matches(&self, base: u64, value: u64) -> bool {
        self.bells.lock().unwrap().values().any(|d| {
            *d == DoorbellMatch {
                gpa: Gpa(base),
                length: 4,
                match_value: Some(value),
            }
        })
    }
    pub fn messages(&self) -> Vec<MsiMessage> {
        self.calls()
            .into_iter()
            .filter_map(|c| if let Call::Msi(m) = c { Some(m) } else { None })
            .collect()
    }
    fn backend(&self) -> Arc<MockReimsGpuBackend> {
        self.mock.get().unwrap().upgrade().unwrap()
    }
}

fn injected() -> VmmError {
    VmmError::Device("fake failure".into())
}
impl HypervisorVm for FakeHv {
    fn caps(&self) -> HypervisorCaps {
        HypervisorCaps {
            doorbell_unique_match_only: self.unique,
            dirty_page_tracking: !self.no_dirty,
            async_gpa_prefault: !self.no_prefault.load(Ordering::Acquire),
            ..Default::default()
        }
    }
    fn create_vcpu(&self, _: u32) -> Result<VcpuHandle, VmmError> {
        Err(VmmError::Unsupported("test vcpu"))
    }
    unsafe fn map_region(&self, gpa: Gpa, m: HostMapping) -> Result<MappingToken, VmmError> {
        let t = MappingToken(self.id());
        self.log(Call::Map(gpa, t, m.track_dirty));
        assert_eq!(m.backing, HostRegionKind::Anonymous);
        assert_eq!(m.prot, MemoryProt::RW);
        assert_eq!(m.host_ptr % 4096, 0);
        if self.fail_map.swap(false, Ordering::SeqCst) {
            return Err(injected());
        }
        self.maps.lock().unwrap().insert(t, gpa);
        Ok(t)
    }
    fn unmap_region(&self, t: MappingToken) -> Result<(), VmmError> {
        self.log(Call::Unmap(t));
        if self.fail_unmap.swap(false, Ordering::SeqCst) {
            return Err(injected());
        }
        let g = self.maps.lock().unwrap().remove(&t).unwrap();
        if g == POOL {
            let events = self.backend().events();
            assert_eq!(
                events
                    .iter()
                    .rev()
                    .find(|e| matches!(e, MockEvent::Removed(a) | MockEvent::Added(a) if *a == g)),
                Some(&MockEvent::Added(g))
            );
        }
        Ok(())
    }
    fn signal_msi(&self, m: MsiMessage) -> Result<(), VmmError> {
        if let Some(callback) = self.on_msi.lock().unwrap().take() {
            callback();
        }
        self.log(Call::Msi(m));
        Ok(())
    }
    fn set_gsi_routes(&self, _: &[GsiRoute]) -> Result<(), VmmError> {
        Err(injected())
    }
    fn register_irqfd(&self, _: u32, _: NotifierHandle) -> Result<Option<IrqFdToken>, VmmError> {
        Ok(None)
    }
    fn unregister_irqfd(&self, _: IrqFdToken) -> Result<(), VmmError> {
        Err(injected())
    }
    fn register_doorbell(
        &self,
        d: DoorbellMatch,
        h: NotifierHandle,
    ) -> Result<Option<DoorbellToken>, VmmError> {
        self.log(Call::Bell(d, h));
        if self.fail_bind.swap(false, Ordering::SeqCst) {
            return Err(injected());
        }
        let mut bells = self.bells.lock().unwrap();
        if self.refuse.load(Ordering::SeqCst)
            || (self.unique
                && bells
                    .values()
                    .any(|b| b.win10_collision_key() == d.win10_collision_key()))
        {
            return Ok(None);
        }
        assert!(!bells.values().any(|b| *b == d));
        let t = DoorbellToken(self.id());
        bells.insert(t, d);
        Ok(Some(t))
    }
    fn unregister_doorbell(&self, t: DoorbellToken) -> Result<(), VmmError> {
        self.log(Call::Off(t));
        if self.fail_unbind.swap(false, Ordering::SeqCst) {
            return Err(injected());
        }
        self.bells.lock().unwrap().remove(&t).unwrap();
        Ok(())
    }
    fn query_dirty_bitmap(
        &self,
        t: MappingToken,
        offset: u64,
        len: u64,
        bits: &mut [u64],
    ) -> Result<(), VmmError> {
        self.log(Call::Dirty(t, offset, len));
        assert!(self.maps.lock().unwrap().contains_key(&t));
        assert_eq!((offset % 4096, len % 4096), (0, 0));
        assert_eq!(bits.len(), (len / 4096).div_ceil(64) as usize);
        if let Some(callback) = self.on_query.lock().unwrap().take() {
            callback();
        }
        if let Some(span) = self.nested.lock().unwrap().take() {
            assert!(self.backend().host().scanout_written(1, Some(span)));
        }
        let mut dirty = self.pages.lock().unwrap();
        for i in 0..len / 4096 {
            if dirty.remove(&(t, offset / 4096 + i)) {
                bits[i as usize / 64] |= 1 << (i % 64);
            }
        }
        if self.fail_query.swap(false, Ordering::SeqCst) {
            return Err(injected());
        }
        Ok(())
    }
    fn prefault_region(&self, t: MappingToken, offset: u64, len: u64) -> Result<(), VmmError> {
        let g = self.maps.lock().unwrap()[&t];
        assert!(self.backend().events().contains(&MockEvent::Added(g)));
        assert_eq!(offset, 0);
        self.log(Call::Prefault(t, len));
        Ok(())
    }
    fn reset(&self) -> Result<(), VmmError> {
        Err(injected())
    }
}
impl IrqSink for FakeHv {
    fn set_gsi_level(&self, _: u32, _: bool) -> Result<(), VmmError> {
        Err(injected())
    }
    fn signal_msi(&self, m: MsiMessage) -> Result<(), VmmError> {
        HypervisorVm::signal_msi(self, m)
    }
}

pub struct Rig {
    pub gpu: Arc<ReimsGpu>,
    pub mock: Arc<MockReimsGpuBackend>,
    pub hv: Arc<FakeHv>,
    pub mem: Arc<GuestMemoryManager>,
    pub bus: Arc<DeviceBus>,
}

impl Rig {
    pub fn new() -> Self {
        Self::with(false, false, false, true)
    }
    pub fn with(connected: bool, unique: bool, opt_in: bool, dirty: bool) -> Self {
        Self::configured(connected, unique, opt_in, dirty, false, None).unwrap()
    }

    pub fn with_timeline() -> Self {
        Self::configured(true, false, false, true, true, None).unwrap()
    }

    pub fn configured(
        connected: bool,
        unique: bool,
        opt_in: bool,
        dirty: bool,
        timeline: bool,
        options: Option<ReimsGpuOptions>,
    ) -> Result<Self, VmmError> {
        let hv = Arc::new(FakeHv {
            unique,
            no_dirty: !dirty,
            ..FakeHv::default()
        });
        let mem = Arc::new(GuestMemoryManager::empty(MemoryLayout::macos_q35()).unwrap());
        let bus = Arc::new(DeviceBus::new());
        let config = ReimsGpuConfig {
            guest_arch: GuestArch::X86_64,
            displays: vec![
                DisplayMode {
                    width: 640,
                    height: 480,
                    refresh_hz: 60
                };
                2
            ],
            pool_base: POOL,
            pool_size: 4 << 20,
            enable_dirty_scanout_watch: true,
            enable_route_doorbell: true,
        };
        let opts = DoorbellOptions {
            control: Some(NotifierHandle::Mock(1)),
            allow_unique_match_control: opt_in,
        };
        let target = hv.clone();
        let factory: BackendFactory = Box::new(move |host| {
            let mock = Arc::new(MockReimsGpuBackend::new(host, connected, (POOL, 4 << 20))?);
            target.mock.set(Arc::downgrade(&mock)).unwrap();
            Ok(mock)
        });
        let id = "gpu0".into();
        let gpu = if let Some(options) = options {
            ReimsGpu::new_with_options(
                id,
                config,
                bus.clone(),
                mem.clone(),
                hv.clone(),
                hv.clone(),
                opts,
                factory,
                options,
            )
        } else if timeline {
            ReimsGpu::new_with_timeline(
                id,
                config,
                bus.clone(),
                mem.clone(),
                hv.clone(),
                hv.clone(),
                opts,
                factory,
                true,
            )
        } else {
            ReimsGpu::new(
                id,
                config,
                bus.clone(),
                mem.clone(),
                hv.clone(),
                hv.clone(),
                opts,
                factory,
            )
        }?;
        Ok(Self {
            gpu,
            mock: hv.backend(),
            hv,
            mem,
            bus,
        })
    }

    pub fn program(&self) {
        for (reg, base) in [
            (0x10, REG),
            (0x18, REGION),
            (0x1c, 0),
            (0x20, PAGES),
            (0x24, SCAN),
        ] {
            self.gpu.config_write(reg, 4, base as u32).unwrap();
        }
    }
    pub fn enable(&self) {
        self.program();
        self.command(6);
    }
    pub fn command(&self, v: u32) {
        self.gpu.config_write(4, 2, v).unwrap();
    }
    pub fn write(&self, off: u64, value: u32) {
        assert_eq!(
            self.bus.mmio_write(Gpa(REG + off), &value.to_le_bytes()),
            BusAccessResult::Handled
        );
    }
    pub fn read(&self, off: u64) -> u32 {
        let mut data = [0; 4];
        assert_eq!(
            self.bus.mmio_read(Gpa(REG + off), &mut data),
            BusAccessResult::Handled
        );
        u32::from_le_bytes(data)
    }
    pub fn request(&self, gpa: Gpa) {
        // SAFETY: Rig installs this exact mock for its host. Tests request fresh
        // GPAs and each allocation is owned by the mock until backend destruction.
        unsafe {
            self.mock.request_pool(gpa, LEN).unwrap();
        }
    }
    pub fn add(&self) {
        self.request(POOL);
        self.gpu.flush_pool().unwrap();
    }
}
