//! Scoped context for the synchronous Layer 3 BackendFactory ABI.
//! Only a native backend constructed for this exact host may import its RAM.
use crate::{
    BackendFactory, DoorbellOptions, Machine, ReimsGpuDevice, Result, Topology, device,
    gpu::dylib::Device, gpu_abi::*, invalid,
};
use fyrun_devices::PciSlot;
use fyrun_gpu_reims::ReimsGpuHost;
use fyrun_memory::{GuestMemoryManager, RegionLease};
use fyrun_types::{AddressRange, AddressRangeKind, Gpa, GuestArch, HostRegionKind, ReimsGpuConfig};
use std::{
    cell::RefCell,
    sync::{Arc, Mutex, OnceLock, Weak},
};

pub(crate) type Display = Arc<OnceLock<Weak<Device>>>;
struct Context {
    host: Arc<dyn ReimsGpuHost>,
    memory: Arc<GuestMemoryManager>,
    ranges: Vec<AddressRange>,
    display: Display,
}

thread_local! {
    static ACTIVE: RefCell<Option<Context>> = const { RefCell::new(None) };
}
struct Scope(Option<Context>);
impl Drop for Scope {
    fn drop(&mut self) {
        ACTIVE.replace(self.0.take());
    }
}

fn bind(
    factory: BackendFactory,
    memory: Arc<GuestMemoryManager>,
    topology: &Topology,
    display: Display,
) -> BackendFactory {
    let ranges = topology
        .plan()
        .ranges
        .iter()
        .filter(|r| r.kind == AddressRangeKind::Ram)
        .copied()
        .collect();
    Box::new(move |host| {
        let context = Context {
            host: host.clone(),
            memory,
            ranges,
            display,
        };
        let _scope = Scope(ACTIVE.replace(Some(context)));
        factory(host)
    })
}

#[derive(Default)]
pub struct Imports {
    ranges: Vec<RvgMemoryRange>,
    files: Vec<RvgMemoryRangeFile>,
    display: Option<Display>,
}
impl Imports {
    fn from_context(ctx: &Context) -> Result<Self> {
        let mut out = Self {
            display: Some(ctx.display.clone()),
            ..Default::default()
        };
        let maps = ctx.memory.host_mappings()?;
        let mut leases = Vec::new();
        for r in &ctx.ranges {
            let lease = ctx.memory.acquire_lease(Gpa(r.start), r.size as usize)?;
            let (_, _, m) = maps
                .iter()
                .find(|(id, g, m)| {
                    *id == lease.region_id() && g.0 == r.start && m.byte_len == r.size
                })
                .ok_or_else(|| device("native GPU RAM mapping mismatch"))?;
            let offset = m.backing_offset;
            let file = match m.backing {
                #[cfg(windows)]
                HostRegionKind::WindowsSection { raw_handle }
                    if raw_handle != 0 && raw_handle != usize::MAX =>
                {
                    RvgMemoryRangeFile {
                        handle: raw_handle as Handle,
                        flags: 0,
                        offset,
                    }
                }
                #[cfg(target_os = "linux")]
                HostRegionKind::LinuxMemfd { raw_fd } if raw_fd >= 0 => RvgMemoryRangeFile {
                    fd: raw_fd,
                    flags: 0,
                    offset,
                },
                HostRegionKind::Anonymous => {
                    return Ok(Self {
                        display: out.display,
                        ..Default::default()
                    });
                }
                _ => return Err(device("invalid native RAM handle")),
            };
            out.ranges.push(RvgMemoryRange {
                physical_address: r.start,
                physical_length: r.size,
                host_address: lease.host_ptr().cast(),
            });
            out.files.push(file);
            leases.push(lease);
        }
        // C copies descriptors and duplicates handles during create. Imported
        // addresses can outlive device release, even after a partial create.
        static PINS: Mutex<Vec<RegionLease>> = Mutex::new(Vec::new());
        crate::lock(&PINS)?.extend(leases);
        Ok(out)
    }
}

// SAFETY: from_context pins the mapped RAM leases before exposing any pointer.
// The vectors own the complete descriptor arrays through synchronous create.
unsafe impl fyrun_gpu_native::dylib::X86Imports for Imports {
    fn new(host: &Arc<dyn ReimsGpuHost>) -> Result<Self> {
        ACTIVE.with_borrow(|ctx| match ctx {
            Some(ctx) if Arc::ptr_eq(&ctx.host, host) => Self::from_context(ctx),
            _ => Ok(Self::default()),
        })
    }
    fn map(&self) -> Option<RvgMemoryMap> {
        (!self.ranges.is_empty()).then_some(RvgMemoryMap {
            ranges: self.ranges.as_ptr(),
            range_count: self.ranges.len(),
        })
    }
    fn files(&self) -> *const std::ffi::c_void {
        if self.files.is_empty() {
            std::ptr::null()
        } else {
            self.files.as_ptr().cast()
        }
    }
    fn publish(self, device_ref: &Arc<Device>) -> Result<()> {
        if let Some(display) = self.display {
            display
                .set(Arc::downgrade(device_ref))
                .map_err(|_| device("duplicate native graphics device"))?;
        }
        Ok(())
    }
}

impl Machine {
    pub fn attach_gpu(
        &mut self,
        config: ReimsGpuConfig,
        bells: DoorbellOptions,
        factory: BackendFactory,
    ) -> Result<()> {
        self.idle()?;
        self.topology.validate_bars(self.wireless.is_some())?;
        if self.gpu.is_some()
            || config.guest_arch != GuestArch::X86_64
            || self.topology.pool.map(|p| (p.gpa, p.length))
                != (config.pool_size != 0).then_some((config.pool_base, config.pool_size))
        {
            return Err(invalid("GPU slot, architecture or pool mismatch"));
        }
        let rom_size = self
            .option_rom
            .as_ref()
            .map_or(0, |r| r.len().max(4096).next_power_of_two() as u32);
        let native = Display::default();
        let factory = bind(
            factory,
            self.memory.mem.clone(),
            &self.topology,
            native.clone(),
        );
        let gpu = ReimsGpuDevice::create(
            "00:04.0".into(),
            config,
            fyrun_gpu_reims::ReimsGpuResources {
                bus: self.bus.clone(),
                mem: self.memory.mem.clone(),
                hv: self.memory.hv.clone(),
                irq: self.pci_irq(PciSlot::ReimsGraphics, 0)?.1,
                bells,
                factory,
            },
            fyrun_gpu_reims::ReimsGpuOptions {
                mmio64: self.topology.mmio64(),
                option_rom: self.option_rom.clone(),
                timeline: false,
            },
        )?;
        self.pci.graphics(&gpu)?;
        self.native = native;
        self.option_rom = None;
        self.gpu_rom_size = rom_size;
        self.gpu = Some(gpu);
        Ok(())
    }

    pub(crate) fn native_device(&self) -> Option<Arc<Device>> {
        self.native.get()?.upgrade()
    }
    /// Actual heap-backed range, which may be smaller than the reserved window.
    pub fn native_gpu_pool_range(&self) -> Option<fyrun_types::SharedPoolSlice> {
        let (gpa, length) = self.native_device()?.pool;
        (length != 0).then_some(fyrun_types::SharedPoolSlice { gpa, length })
    }
    pub(crate) fn notify_gpu_resume(&self) {
        if let Some(dev) = self.native_device()
            && let Some(resumed) = dev.ext.resumed
        {
            // SAFETY: Borrowed live device. No adapter locks across IRQ callbacks.
            unsafe { resumed(dev.h.as_ptr()) }
        }
    }
    pub fn set_gpu_display_connected(&self, index: u32, connected: bool) -> Result<()> {
        let dev = self
            .native_device()
            .ok_or_else(|| device("native GPU unavailable"))?;
        let set = dev
            .ext
            .set_display_connected
            .ok_or_else(|| device("display hotplug unavailable"))?;
        // SAFETY: The device stays alive and C validates the display index.
        crate::gpu_stream::status(unsafe { set(dev.h.as_ptr(), index, connected.into()) }, &[])
    }
    /// Final process shutdown only. The calling thread must exit immediately
    /// afterwards. A false result requires immediate exit without exit handlers.
    /// No thread may subsequently call into this native library.
    pub fn close_for_exit(self, timeout_ms: u64) -> Result<bool> {
        let finish = self
            .native_device()
            .and_then(|dev| dev.ext.quiesce_for_exit);
        self.close()?;
        // SAFETY: The ABI requires process-lifetime exports. All frames and the
        // machine's device have been released before the final, process-wide call.
        Ok(finish.is_none_or(|quiesce| unsafe { quiesce(timeout_ms) }))
    }
}
