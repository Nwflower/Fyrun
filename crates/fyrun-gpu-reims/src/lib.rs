//! Native OS-independent reims-graphics-pci transport.
#![deny(unsafe_code)]

#[allow(unsafe_code)] // Native span and callback contracts.
mod backend;
mod bars;
mod doorbell;
mod edid;
#[allow(unsafe_code)] // Pinned backing and HV map calls.
mod mapping;
mod mmio;
#[allow(unsafe_code)] // Test implementation of the native span contracts.
mod mock;
mod msix;
mod pci;
mod pool;
#[allow(unsafe_code)] // Journal reads and writes pinned guest chunks.
mod restore;
mod scanout;
mod timeline;
#[allow(unsafe_code)] // Streaming reads of pinned guest chunks.
mod vmstate;

use ReimsGpuBarLayout as Layout;
pub use backend::*;
pub use edid::generate_edid;
use fyrun_core::bus::DeviceBus;
use fyrun_hypervisor::HypervisorVm;
use fyrun_memory::GuestMemoryManager;
pub use fyrun_types::ReimsGpuBarLayout;
use fyrun_types::{Gpa, IrqSink, NotifierHandle, ReimsGpuConfig, VmmError};
pub use mock::{MockEvent, MockReimsGpuBackend};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard, RwLock, Weak};
use std::thread::JoinHandle;
use std::time::Duration;
pub use timeline::{TIMELINE_SLOTS, Timeline, TimelinePage};

pub const PCI_VENDOR_ID: u16 = Layout::PCI_VENDOR_ID;
pub const PCI_DEVICE_ID: u16 = Layout::PCI_DEVICE_ID;
pub const BAR2_REGION_SIZE: u64 = Layout::BAR2_REGION_SIZE;
pub const BAR5_SIZE: u64 = 256 << 20;
pub const MAX_DISPLAYS: u32 = Layout::MAX_DISPLAYS;

fn error(reason: impl ToString) -> VmmError {
    VmmError::Device(reason.to_string())
}
fn lock<T>(m: &Mutex<T>) -> Result<MutexGuard<'_, T>, VmmError> {
    m.lock().map_err(|_| error("GPU lock poisoned"))
}

/// The machine owns the control notifier for the lifetime of this transport.
/// On unique-match hosts opt in only if all partition devices coordinate match keys.
#[derive(Default)]
pub struct DoorbellOptions {
    pub control: Option<NotifierHandle>,
    pub allow_unique_match_control: bool,
}

/// Half-open guest physical address interval, in bytes.
pub type GpaRange = std::ops::Range<u64>;

#[derive(Default)]
pub struct ReimsGpuOptions {
    pub timeline: bool,
    /// Immutable PCI expansion ROM, between 1 byte and 16 MiB.
    pub option_rom: Option<Vec<u8>>,
    /// Optional high PCI window. Also enables wide BAR4 when BAR5 is free.
    pub mmio64: Option<GpaRange>,
}

/// Owner of one PCI function. Bus handlers hold weak references. Lifecycle operations
/// exclude in-flight exits, but concurrent exits share the read side.
pub struct ReimsGpu {
    id: String,
    timeline: Option<Arc<Timeline>>,
    live: RwLock<Option<Live>>,
    host: Arc<Host>,
}

struct Live {
    device: Weak<ReimsGpu>,
    backend: Arc<dyn ReimsGpuBackend>,
    region: HostSpan,
    scanouts: Option<HostSpan>,
    rom: Vec<u8>,
    mmio64: Option<GpaRange>,
    bus: Arc<DeviceBus>,
    mem: Arc<GuestMemoryManager>,
    pci: Mutex<pci::Pci>,
    bar5_mapped: AtomicBool,
    bar5_changing: AtomicBool,
    worker: JoinHandle<Result<(), VmmError>>,
    quiesced: bool,
    backend_quiesced: bool,
    restore_failed: bool,
    restore_irq: bool,
}

struct Host {
    closed: AtomicBool,
    paused: AtomicBool,
    irq_gate: RwLock<()>,
    restore: Mutex<Option<restore::Callbacks>>,
    fault: Mutex<Option<VmmError>>,
    hv: Arc<dyn HypervisorVm>,
    irq: Arc<dyn IrqSink>,
    config: ReimsGpuConfig,
    control: Option<NotifierHandle>,
    bars: Mutex<bars::Bars>,
    msix: Mutex<msix::Msix>,
    watch: scanout::Watches,
    queue: Mutex<pool::Queue>,
    flush_timeout: Mutex<Duration>,
}

impl Host {
    fn paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }
    fn closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }
    fn fail(&self, e: VmmError) {
        self.fault
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get_or_insert(e);
    }
    fn healthy(&self) -> Result<(), VmmError> {
        if self.closed() {
            return Err(error("GPU closed"));
        }
        lock(&self.fault)?.clone().map_or(Ok(()), Err)
    }
    fn tracking(&self) -> bool {
        self.config.enable_dirty_scanout_watch && self.hv.caps().dirty_page_tracking
    }
}

/// Host resources supplied by the machine for one GPU instance.
pub struct ReimsGpuResources {
    pub bus: Arc<DeviceBus>,
    pub mem: Arc<GuestMemoryManager>,
    pub hv: Arc<dyn HypervisorVm>,
    pub irq: Arc<dyn IrqSink>,
    pub bells: DoorbellOptions,
    pub factory: BackendFactory,
}

impl ReimsGpu {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: String,
        config: ReimsGpuConfig,
        bus: Arc<DeviceBus>,
        mem: Arc<GuestMemoryManager>,
        hv: Arc<dyn HypervisorVm>,
        irq: Arc<dyn IrqSink>,
        bells: DoorbellOptions,
        factory: BackendFactory,
    ) -> Result<Arc<Self>, VmmError> {
        Self::create(
            id,
            config,
            ReimsGpuResources {
                bus,
                mem,
                hv,
                irq,
                bells,
                factory,
            },
            ReimsGpuOptions::default(),
        )
    }

    /// Opt in at construction so the VMState version is stable for the
    /// device lifetime. The machine owns negotiation and guest mapping.
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_timeline(
        id: String,
        config: ReimsGpuConfig,
        bus: Arc<DeviceBus>,
        mem: Arc<GuestMemoryManager>,
        hv: Arc<dyn HypervisorVm>,
        irq: Arc<dyn IrqSink>,
        bells: DoorbellOptions,
        factory: BackendFactory,
        enabled: bool,
    ) -> Result<Arc<Self>, VmmError> {
        Self::create(
            id,
            config,
            ReimsGpuResources {
                bus,
                mem,
                hv,
                irq,
                bells,
                factory,
            },
            ReimsGpuOptions {
                timeline: enabled,
                ..Default::default()
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_with_options(
        id: String,
        config: ReimsGpuConfig,
        bus: Arc<DeviceBus>,
        mem: Arc<GuestMemoryManager>,
        hv: Arc<dyn HypervisorVm>,
        irq: Arc<dyn IrqSink>,
        bells: DoorbellOptions,
        factory: BackendFactory,
        options: ReimsGpuOptions,
    ) -> Result<Arc<Self>, VmmError> {
        Self::create(
            id,
            config,
            ReimsGpuResources {
                bus,
                mem,
                hv,
                irq,
                bells,
                factory,
            },
            options,
        )
    }

    /// Fix device options, including the VMState version, before binding the backend.
    pub fn create(
        id: String,
        config: ReimsGpuConfig,
        resources: ReimsGpuResources,
        options: ReimsGpuOptions,
    ) -> Result<Arc<Self>, VmmError> {
        let ReimsGpuResources {
            bus,
            mem,
            hv,
            irq,
            bells,
            factory,
        } = resources;
        config.validate()?;
        let ReimsGpuOptions {
            timeline,
            option_rom,
            mmio64,
        } = options;
        if let Some(range) = &mmio64
            && (range.start < 1 << 32
                || range.is_empty()
                || !(range.start | range.end).is_multiple_of(4096))
        {
            return Err(error("invalid GPU MMIO64 window"));
        }
        let rom = match option_rom {
            None => Vec::new(),
            Some(mut bytes) => {
                if bytes.is_empty() || bytes.len() > 16 << 20 {
                    return Err(error("invalid GPU option ROM size"));
                }
                bytes.resize(bytes.len().next_power_of_two().max(4096), 0);
                bytes
            }
        };
        let control = bells
            .control
            .filter(|_| !hv.caps().doorbell_unique_match_only || bells.allow_unique_match_control);
        let (tx, rx) = mpsc::channel();
        let host = Arc::new(Host {
            closed: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            irq_gate: RwLock::default(),
            restore: Mutex::default(),
            fault: Mutex::default(),
            hv,
            irq,
            config,
            control,
            bars: Mutex::default(),
            msix: Mutex::default(),
            watch: scanout::Watches::default(),
            queue: Mutex::new(pool::Queue::new(tx)),
            flush_timeout: Mutex::new(Duration::from_secs(5)),
        });
        let init = || {
            let backend = factory(host.clone())?;
            let region = backend.region();
            let scanouts = backend.scanouts();
            region.validate()?;
            if let Some(scanouts) = scanouts {
                scanouts.validate()?;
            }
            if region.len != BAR2_REGION_SIZE || scanouts.is_some_and(|s| s.len != BAR5_SIZE) {
                return Err(error("invalid GPU BAR backing"));
            }
            if let Some(handle) = control {
                backend.set_control_doorbell(handle)?;
            }
            let worker = pool::start(host.clone(), mem.clone(), backend.clone(), rx)?;
            Ok((backend, region, scanouts, worker))
        };
        let (backend, region, scanouts, worker) =
            init().inspect_err(|_| host.closed.store(true, Ordering::Release))?;
        Ok(Arc::new_cyclic(|device| Self {
            id,
            timeline: timeline.then(|| Arc::new(Timeline::new())),
            host,
            live: RwLock::new(Some(Live {
                device: device.clone(),
                backend,
                region,
                scanouts,
                rom,
                mmio64,
                mem,
                bus,
                pci: Mutex::default(),
                bar5_mapped: AtomicBool::new(false),
                bar5_changing: AtomicBool::new(false),
                worker,
                quiesced: false,
                backend_quiesced: false,
                restore_failed: false,
                restore_irq: false,
            })),
        }))
    }

    fn access<T>(&self, f: impl FnOnce(&Live) -> Result<T, VmmError>) -> Result<T, VmmError> {
        let guard = self
            .live
            .read()
            .map_err(|_| error("GPU lifecycle poisoned"))?;
        f(guard.as_ref().ok_or_else(|| error("GPU closed"))?)
    }

    fn exclusive<T>(
        &self,
        f: impl FnOnce(&mut Live) -> Result<T, VmmError>,
    ) -> Result<T, VmmError> {
        let mut guard = self
            .live
            .write()
            .map_err(|_| error("GPU lifecycle poisoned"))?;
        f(guard.as_mut().ok_or_else(|| error("GPU closed"))?)
    }

    pub fn timeline(&self) -> Option<Arc<Timeline>> {
        self.timeline.clone()
    }

    pub fn fault(&self) -> Option<VmmError> {
        self.host
            .fault
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn reset(&self) -> Result<(), VmmError> {
        if self.host.paused() {
            return Err(error("GPU quiesced"));
        }
        self.exclusive(|live| {
            if live.quiesced {
                return Err(error("GPU quiesced"));
            }
            self.reset_live(live)
                .inspect_err(|e| self.host.fail(e.clone()))
        })
    }

    fn reset_live(&self, live: &Live) -> Result<(), VmmError> {
        *lock(&self.host.msix)? = msix::Msix::default();
        self.host.drain_interrupts()?;
        lock(&self.host.bars)?.suspend(&self.host)?;
        live.backend.reset()?;
        if let Some(timeline) = &self.timeline {
            timeline.stop();
            timeline.publish(&[0; TIMELINE_SLOTS]);
        }
        let mut pci = lock(&live.pci)?;
        *pci = pci::Pci::default();
        self.host.watch.invalidate();
        let mut bars = lock(&self.host.bars)?;
        bars.reconcile(&self.host, live, &pci)?;
        bars.bells.clear(&self.host)?;
        bars.resume(&self.host)?;
        if let Some(timeline) = &self.timeline {
            timeline.start();
        }
        Ok(())
    }

    /// Set the wait budget for subsequent pool fences, including quiesce and restore.
    /// Defaults to five seconds. Timing out cancels only the waiter.
    pub fn set_pool_flush_timeout(&self, timeout: Duration) -> Result<(), VmmError> {
        *lock(&self.host.flush_timeout)? = timeout;
        Ok(())
    }

    /// Wait for earlier pool callbacks. Never call this while holding a pool lease.
    pub fn flush_pool(&self) -> Result<(), VmmError> {
        self.host.flush()
    }

    /// Stops callbacks, detaches MMIO, drains FIFO and retires BAR5 before BAR2.
    pub fn close(&self) -> Result<(), VmmError> {
        let mut slot = self.live.write().unwrap_or_else(|p| p.into_inner());
        let Some(live) = slot.take() else {
            return self.fault().map_or(Ok(()), Err);
        };
        self.host.closed.store(true, Ordering::Release);
        if let Some(timeline) = &self.timeline {
            timeline.stop();
            timeline.publish(&[0; TIMELINE_SLOTS]);
        }
        let interrupts = self.host.drain_interrupts();
        self.host.watch.invalidate();
        let mut bars = self.host.bars.lock().unwrap_or_else(|p| p.into_inner());
        let detach = bars.detach(&self.host, &live.bus);
        drop(bars);
        self.host
            .queue
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .close();
        let drain = live
            .worker
            .join()
            .unwrap_or_else(|_| Err(error("pool worker panicked")));
        let retire = self
            .host
            .bars
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retire(&self.host, &live.mem);
        let result = interrupts.and(detach).and(drain).and(retire);
        if let Err(e) = &result {
            self.host.fail(e.clone());
            // A failed detach can leave the hypervisor referencing a notifier or memory.
            std::mem::forget(live.backend);
        }
        result
    }
}

impl Drop for ReimsGpu {
    fn drop(&mut self) {
        if let Err(e) = self.close() {
            self.host.fail(e);
        }
    }
}

impl ReimsGpuHost for Host {
    fn raise_interrupt(&self, vector: u32) {
        if vector == 0
            && !self.closed()
            && let Err(e) = self.interrupt()
        {
            self.fail(e);
        }
    }

    #[allow(unsafe_code)] // Required by the native pool callback contract.
    unsafe fn pool_add(&self, gpa: Gpa, host: std::ptr::NonNull<u8>, len: u64) {
        self.enqueue(pool::Work::Add(gpa, HostSpan { ptr: host, len }));
    }
    fn pool_remove(&self, gpa: Gpa, len: u64) {
        self.enqueue(pool::Work::Remove(gpa, len));
    }
    fn scanout_written(&self, display: u32, span: Option<ScanoutSpan>) -> bool {
        self.watch.poll(self, display, span)
    }
    fn route_doorbell(
        &self,
        route: u64,
        site: DoorbellSite,
        ring_id: u32,
        notifier: Option<NotifierHandle>,
    ) -> bool {
        if self.closed() {
            return false;
        }
        let result =
            lock(&self.bars).and_then(|mut b| b.route(self, route, site, ring_id, notifier));
        result.unwrap_or_else(|e| {
            self.fail(e);
            false
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pci_ids_match_reims_vgpu_header() {
        assert_eq!(PCI_VENDOR_ID, 4660);
        assert_eq!(PCI_DEVICE_ID, 21063);
    }
}
