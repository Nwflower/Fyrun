use fyrun_machine_x86::gpu_abi::*;
use fyrun_types::ReimsGpuBarLayout as Bar;
use std::mem::offset_of;
#[test]
fn c_layout() {
    assert_eq!(size_of::<RvgGraphicsDeviceConfig>(), 96);
    assert_eq!(offset_of!(RvgGraphicsDeviceConfig, callbacks), 8);
    assert_eq!(offset_of!(RvgGraphicsDeviceConfig, guest_arch), 40);
    assert_eq!(
        offset_of!(RvgGraphicsDeviceConfig, pool_physical_address),
        56
    );
    assert_eq!(offset_of!(RvgGraphicsDeviceConfig, headless_modes), 80);
    assert_eq!(offset_of!(RvgGraphicsDeviceConfig, loads_snapshot), 92);
    assert_eq!(size_of::<RvgGraphicsCallbacks>(), 80);
    assert_eq!(offset_of!(RvgGraphicsCallbacks, route_doorbell), 48);
    assert_eq!(offset_of!(RvgGraphicsCallbacks, scanout_written), 72);
    assert_eq!(size_of::<RvgDisplayCoord>(), 4);
    assert_eq!(size_of::<RvgCursorGlyph>(), 32);
    assert_eq!(
        [
            RVG_OK,
            RVG_ERR_INVALID_ARGUMENT,
            RVG_ERR_METAL,
            RVG_ERR_GPU,
            RVG_ERR_HOST_RESOURCES
        ],
        [0, 1, 3, 4, 5]
    );
    assert_eq!(RVG_WHY_LENGTH, 1024);
    assert_eq!(
        (Bar::PCI_VENDOR_ID, Bar::PCI_DEVICE_ID, Bar::PCI_CLASS),
        (4660, 21063, 896)
    );
    assert_eq!(
        [
            Bar::PCI_BAR_REGISTERS,
            Bar::PCI_BAR_REGION,
            Bar::PCI_BAR_DOORBELLS,
            Bar::PCI_BAR_SCANOUTS
        ],
        [0, 2, 4, 5]
    );
    assert_eq!(
        (
            Bar::BAR0_REGISTERS_SIZE,
            Bar::BAR0_MSIX_OFFSET,
            Bar::BAR0_REG_DOORBELL
        ),
        (4096, 2048, 32)
    );
    assert_eq!(
        (Bar::BAR4_DOORBELLS_SIZE, Bar::BAR4_DOORBELL_PAGE_SIZE),
        (4194304, 16384)
    );
}

use crate::common::gpu_mock::{BASE, TABLE, Trace, api};
use fyrun_core::bus::DeviceBus;
use fyrun_gpu_reims::{
    DoorbellSite, ReimsGpu, ReimsGpuBackend, ReimsGpuHost, ScanoutBar, ScanoutSpan,
};
use fyrun_host::{HostEvent, HostLibrary};
use fyrun_machine_x86::{
    DoorbellOptions, NativeGpuOptions, NativeReimsGpuBackend, native_gpu_factory,
};
use fyrun_memory::GuestMemoryManager;
use fyrun_types::{
    BusAccessResult::Handled, DisplayMode, Gpa, GuestArch, MemoryLayout, NotifierHandle,
    ReimsGpuConfig, VmmError,
};
use std::{
    ptr::NonNull,
    sync::{Arc, atomic::Ordering::SeqCst},
};

#[cfg(windows)]
const SYSTEM: &str = "kernel32.dll";
#[cfg(target_os = "linux")]
const SYSTEM: &str = "libc.so.6";
fn cfg() -> ReimsGpuConfig {
    ReimsGpuConfig {
        guest_arch: GuestArch::X86_64,
        displays: vec![
            DisplayMode {
                width: 640,
                height: 480,
                refresh_hz: 60
            };
            2
        ],
        pool_base: Gpa(BASE),
        pool_size: 2 << 20,
        enable_dirty_scanout_watch: true,
        enable_route_doorbell: true,
    }
}

struct Observed(Arc<Trace>, Arc<dyn ReimsGpuHost>);
impl ReimsGpuHost for Observed {
    fn raise_interrupt(&self, v: u32) {
        self.0.interrupts.fetch_add(1, SeqCst);
        self.1.raise_interrupt(v)
    }
    unsafe fn pool_add(&self, gpa: Gpa, p: NonNull<u8>, len: u64) {
        // SAFETY: Forward the caller's exclusive mapping, retained by Trace.
        unsafe { self.1.pool_add(gpa, p, len) }
    }
    fn pool_remove(&self, gpa: Gpa, len: u64) {
        self.1.pool_remove(gpa, len)
    }
    fn scanout_written(&self, d: u32, s: Option<ScanoutSpan>) -> bool {
        if s.is_some_and(|span| span.bar == ScanoutBar::Scanouts) {
            self.0.dirty.fetch_add(1, SeqCst);
        }
        self.1.scanout_written(d, s)
    }
    fn route_doorbell(
        &self,
        id: u64,
        site: DoorbellSite,
        ring: u32,
        n: Option<NotifierHandle>,
    ) -> bool {
        if site == DoorbellSite::Page(1) {
            self.0.route.fetch_add(1, SeqCst);
        }
        self.1.route_doorbell(id, site, ring, n)
    }
}
struct PanicHost;
impl ReimsGpuHost for PanicHost {
    fn raise_interrupt(&self, _: u32) {
        panic!("caught test IRQ")
    }
    unsafe fn pool_add(&self, _: Gpa, _: NonNull<u8>, _: u64) {
        panic!("caught test pool")
    }
    fn pool_remove(&self, _: Gpa, _: u64) {
        panic!("caught test remove")
    }
    fn scanout_written(&self, _: u32, _: Option<ScanoutSpan>) -> bool {
        panic!("caught test watch")
    }
    fn route_doorbell(&self, _: u64, _: DoorbellSite, _: u32, _: Option<NotifierHandle>) -> bool {
        panic!("caught test route")
    }
}
fn opts() -> NativeGpuOptions {
    NativeGpuOptions {
        connected_displays: 1,
        loads_snapshot: true,
    }
}
// Limit the test process to one live 1.25 GiB graphics allocation.
static GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());
#[test]
fn missing_library_and_symbols() {
    assert!(HostLibrary::open("missing-q35-reims-vgpu-123.dll").is_err());
    let lib = Arc::new(HostLibrary::open(SYSTEM).unwrap());
    assert!(lib.symbol_ptr("rvg_graphics_device_create").is_err());
    // SAFETY: No matching export exists, so no mismatched function can be called.
    let factory = unsafe { native_gpu_factory(lib, cfg(), opts()) };
    assert!(matches!(
        factory(Arc::new(PanicHost)),
        Err(VmmError::Device(_))
    ));
}

#[test]
fn native_transport_callbacks_mapping_and_release() {
    let _slot = GPU.lock().unwrap();
    let hv = Arc::new(super::control_gpu::Recorder::default());
    let irq = super::control_gpu::machine(hv.clone());
    let bus = Arc::new(DeviceBus::new());
    let mem = Arc::new(GuestMemoryManager::empty(MemoryLayout::macos_q35()).unwrap());
    let module = Arc::new(HostLibrary::open(SYSTEM).unwrap());
    let trace = Trace::new(&module);
    let shared = trace.clone();
    let event = HostEvent::new().unwrap();
    let bells = DoorbellOptions {
        control: Some(event.notifier_handle()),
        allow_unique_match_control: true,
    };
    let gpu = ReimsGpu::new(
        "gpu".into(),
        cfg(),
        bus.clone(),
        mem.clone(),
        hv.clone(),
        irq.interrupts().source(33).unwrap(),
        bells,
        Box::new(move |host| {
            let observed = Arc::new(Observed(shared, host));
            // SAFETY: Static fixture code with real aligned mappings held through release.
            let native = unsafe {
                NativeReimsGpuBackend::from_vtable(api(), Some(module), observed, &cfg(), opts())
            }?;
            native.snapshot_check()?;
            native.quiesce()?;
            let mut data = vec![];
            native.snapshot_save(&mut data)?;
            assert_eq!(data, b"ok");
            assert!(native.snapshot_load(&mut &data[..1]).is_err());
            native.snapshot_load(&mut data.as_slice())?;
            native.unquiesce()?;
            Ok(Arc::new(native))
        }),
    )
    .unwrap();
    assert!(trace.control.load(SeqCst));
    for (reg, val) in [
        (0x10, 0x91000000),
        (0x18, 0x40000000),
        (0x20, 0x90000000),
        (0x24, 0x80000000),
        (4, 6),
    ] {
        gpu.config_write(reg, 4, val).unwrap();
    }
    let write = |addr, v: u32| assert_eq!(bus.mmio_write(Gpa(addr), &v.to_le_bytes()), Handled);
    for (off, v) in [(0x800, 0xfee00000), (0x808, 0x59), (0x80c, 0)] {
        write(0x91000000 + off, v)
    }
    gpu.config_write(0x40, 4, 0x80000000).unwrap();
    write(0x91000020, 11);
    let mut data = [0; 4];
    assert_eq!(bus.mmio_read(Gpa(0x91000020), &mut data), Handled);
    assert_eq!(u32::from_le_bytes(data), 11);
    assert_eq!(hv.msgs.lock().unwrap()[0].data, 0x59);
    write(0x90004000, 27);
    assert_eq!(trace.bell.load(SeqCst), 27);
    let cb = TABLE.take().unwrap();
    // SAFETY: The fixture holds the pool allocation and callback cookie until release.
    unsafe {
        cb.pool_add.unwrap()(cb.ctx, BASE, trace.pool.as_ptr().cast(), 65536);
        gpu.flush_pool().unwrap();
        assert!(trace.added.load(SeqCst));
        fyrun_types::GuestMemory::write_gpa(mem.as_ref(), Gpa(BASE), &[42]).unwrap();
        cb.pool_remove.unwrap()(cb.ctx, BASE, 65536);
        gpu.flush_pool().unwrap();
        assert!(trace.removed.load(SeqCst));
        cb.scanout_written.unwrap()(cb.ctx, 1, 5, 4096, 4096);
        cb.scanout_written.unwrap()(cb.ctx, 1, 0, 0, 0);
        #[cfg(target_os = "linux")]
        if let NotifierHandle::LinuxEventFd(fd) = event.notifier_handle() {
            assert!(cb.route_doorbell.unwrap()(cb.ctx, 1, 1, 2, fd));
        }
        #[cfg(windows)]
        assert!(cb.route_doorbell.is_none());
        #[cfg(target_os = "linux")]
        assert!(cb.route_doorbell.unwrap()(cb.ctx, 1, 1, 2, -1));
    }
    assert_eq!(trace.dirty.load(SeqCst), 1);
    assert_eq!(trace.route.load(SeqCst) > 0, cfg!(target_os = "linux"));
    gpu.reset().unwrap();
    assert_eq!(trace.resets.load(SeqCst), 1);
    gpu.close().unwrap();
    assert_eq!(trace.interrupts.load(SeqCst), 2);
    assert!(trace.released.load(SeqCst) && trace.module.upgrade().is_none());
    // SAFETY: The pinned ABI explicitly permits this late interrupt.
    unsafe { cb.raise_interrupt.unwrap()(cb.ctx, 0) }
    assert_eq!(trace.interrupts.load(SeqCst), 2);
}

#[test]
fn ffi_panic_containment_and_failed_create_cleanup() {
    let _slot = GPU.lock().unwrap();
    let module = Arc::new(HostLibrary::open(SYSTEM).unwrap());
    let trace = Trace::new(&module);
    // SAFETY: Static device ABI with storage owned by Trace.
    let native = unsafe {
        NativeReimsGpuBackend::from_vtable(api(), Some(module), Arc::new(PanicHost), &cfg(), opts())
    }
    .unwrap();
    let cb = TABLE.take().unwrap();
    // SAFETY: All callbacks and storage remain registered through this block.
    unsafe {
        cb.raise_interrupt.unwrap()(cb.ctx, 0);
        cb.pool_add.unwrap()(cb.ctx, BASE, trace.pool.as_ptr().cast(), 65536);
        cb.pool_remove.unwrap()(cb.ctx, BASE, 65536);
        assert!(cb.scanout_written.unwrap()(cb.ctx, 0, 2, 0, 4096));
        #[cfg(target_os = "linux")]
        assert!(!cb.route_doorbell.unwrap()(cb.ctx, 1, u32::MAX, 2, -1));
    }
    assert!(native.snapshot_check().is_err());
    drop(native);
    assert!(trace.released.load(SeqCst));
    drop(trace);
    extern "C" fn invalid_region(_: *const std::ffi::c_void, _: *mut u64) -> Handle {
        std::ptr::null_mut()
    }
    let module = Arc::new(HostLibrary::open(SYSTEM).unwrap());
    let trace = Trace::new(&module);
    let mut table = api();
    table.region = invalid_region;
    // SAFETY: A missing span can be rejected before accessing any of its bytes.
    let result = unsafe {
        NativeReimsGpuBackend::from_vtable(table, Some(module), Arc::new(PanicHost), &cfg(), opts())
    };
    assert!(matches!(result, Err(VmmError::Device(_))));
    assert!(trace.released.load(SeqCst));
}
