//! Static C exports for exercising the production loader without an installed graphics driver.
use fyrun_gpu_reims::BAR2_REGION_SIZE;
use fyrun_host::SharedRegion;
use fyrun_machine_arm64::platform::gpu_abi::*;
use fyrun_types::{DisplayMode, Gpa, GuestArch, ReimsGpuConfig};
use std::{
    cell::Cell,
    ffi::{c_char, c_void},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering::SeqCst},
    },
};

pub const POOL: u64 = 8 << 30;
pub fn config() -> ReimsGpuConfig {
    ReimsGpuConfig {
        guest_arch: GuestArch::Arm64,
        displays: vec![DisplayMode {
            width: 1280,
            height: 720,
            refresh_hz: 60,
        }],
        pool_base: Gpa(POOL),
        pool_size: 2 << 20,
        enable_dirty_scanout_watch: true,
        enable_route_doorbell: true,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum InterruptAt {
    Quiesce,
    Save,
    Load,
}

#[derive(Default)]
pub struct Trace {
    pub interrupt_at: Option<InterruptAt>,
    pub value: AtomicU32,
    pub bell: AtomicU32,
    pub added: AtomicBool,
    pub removed: AtomicBool,
    pub released: AtomicBool,
    pub stopped: AtomicBool,
    pub loads: AtomicU32,
    pub reject_next_load: AtomicBool,
}

thread_local! {
    static NEXT: Cell<Option<Arc<Trace>>> = const { Cell::new(None) };
    pub static CALLBACKS: Cell<Option<RvgGraphicsCallbacks>> = const { Cell::new(None) };
}

struct Device {
    trace: Arc<Trace>,
    bar: SharedRegion,
    cb: RvgGraphicsCallbacks,
}

impl Device {
    fn inject_interrupt(&self, at: InterruptAt) {
        if self.trace.interrupt_at == Some(at)
            && let Some(raise) = self.cb.raise_interrupt
        {
            // SAFETY: The callback cookie is registered while this native call is in progress.
            unsafe { raise(self.cb.ctx, 0) }
        }
    }
}

fn dev<'a>(h: *const c_void) -> &'a Device {
    // SAFETY: Only called synchronously by fixture exports on a live, aligned create handle.
    unsafe { &*h.cast::<Device>() }
}

extern "C" fn create(raw: *const RvgGraphicsDeviceConfig, out: *mut Handle) -> Status {
    // SAFETY: The adapter lends a complete C config with aligned nested inputs through create.
    let cfg = unsafe { &*raw };
    if cfg.struct_size != 96
        || cfg.guest_arch != RVG_GUEST_ARCH_ARM64
        || cfg.connected_displays != 0
        || cfg.pool_physical_address != POOL
        || cfg.pool_physical_length != 2 << 20
        || cfg.callbacks.is_null()
        || cfg.headless_modes.is_null()
        || cfg.display_count != 1
    {
        return RVG_ERR_INVALID_ARGUMENT;
    }
    // SAFETY: Both non-null pointers name a complete entry valid during this call.
    let (cb, mode) = unsafe { (*cfg.callbacks, *cfg.headless_modes) };
    if cb.struct_size != 80
        || cb.ctx.is_null()
        || mode.x != 1280
        || mode.y != 720
        || cb.pool_add.is_none()
        || cb.pool_remove.is_none()
        || cb.raise_interrupt.is_none()
        || cb.scanout_written.is_none()
    {
        return RVG_ERR_INVALID_ARGUMENT;
    }
    if !cfg.memory_map.is_null() {
        // SAFETY: A non-null test map contains one aligned, pinned, writable RAM range.
        let range = unsafe { &*(*cfg.memory_map).ranges };
        if range.physical_length < 2 || range.host_address.is_null() {
            return RVG_ERR_INVALID_ARGUMENT;
        }
        let p = range.host_address.cast::<u8>();
        // SAFETY: The fixture has exclusive access to the first two guest bytes during create.
        unsafe { p.add(1).write(p.read()) };
    }
    let Some(trace) = NEXT.take() else {
        return RVG_ERR_HOST_RESOURCES;
    };
    let Ok(bar) = SharedRegion::new(BAR2_REGION_SIZE as usize) else {
        return RVG_ERR_HOST_RESOURCES;
    };
    CALLBACKS.set(Some(cb));
    // SAFETY: The adapter lends a writable handle slot, returned only to release.
    unsafe { out.write(Box::into_raw(Box::new(Device { trace, bar, cb })).cast()) };
    RVG_OK
}

extern "C" fn release(h: Handle) {
    // SAFETY: The final owner returns exactly the box allocated in create.
    let d = unsafe { Box::from_raw(h.cast::<Device>()) };
    d.trace.released.store(true, SeqCst);
}

extern "C" fn region(h: *const c_void, n: *mut u64) -> Handle {
    // SAFETY: The caller provided an aligned size output and owns the handle.
    unsafe { n.write(BAR2_REGION_SIZE) };
    dev(h).bar.as_ptr().cast()
}
extern "C" fn scanouts(_: *const c_void, n: *mut u64) -> Handle {
    // SAFETY: The caller provided an aligned size output.
    unsafe { n.write(0) };
    std::ptr::null_mut()
}
extern "C" fn scanouts_open(_: *const c_void) -> u32 {
    0
}
extern "C" fn pool_range(_: *const c_void, n: *mut u64) -> u64 {
    // SAFETY: The caller provided an aligned size output.
    unsafe { n.write(2 << 20) };
    POOL
}
extern "C" fn pool_added(h: Handle, gpa: u64) -> Status {
    dev(h).trace.added.store(gpa == POOL, SeqCst);
    RVG_OK
}
extern "C" fn pool_removed(h: Handle, gpa: u64) -> Status {
    dev(h).trace.removed.store(gpa == POOL, SeqCst);
    RVG_OK
}
extern "C" fn mmio_read(h: Handle, _: u64) -> u32 {
    dev(h).trace.value.load(SeqCst)
}
extern "C" fn mmio_write_taking(h: Handle, offset: u64, value: u32) {
    let d = dev(h);
    d.trace.value.store(value, SeqCst);
    if offset == 32
        && let Some(raise) = d.cb.raise_interrupt
    {
        // SAFETY: The copied callback accepts the registered opaque cookie and vector zero.
        unsafe { raise(d.cb.ctx, 0) }
    }
}
extern "C" fn doorbell_write(h: Handle, offset: u64, value: u32) {
    if offset == 0x4000 {
        dev(h).trace.bell.store(value, SeqCst)
    }
}
extern "C" fn set_doorbell(_: Handle, _: Bell) -> Status {
    RVG_OK
}
extern "C" fn reset(h: Handle) {
    dev(h).trace.value.store(0, SeqCst)
}
extern "C" fn snapshot_check(_: *const c_void, _: *mut c_char, len: usize) -> Status {
    if len == 1024 {
        RVG_OK
    } else {
        RVG_ERR_INVALID_ARGUMENT
    }
}
extern "C" fn quiesce(h: Handle, _: *mut c_char, _: usize) -> Status {
    dev(h).trace.stopped.store(true, SeqCst);
    dev(h).inject_interrupt(InterruptAt::Quiesce);
    RVG_OK
}
extern "C" fn unquiesce(h: Handle) -> Status {
    dev(h).trace.stopped.store(false, SeqCst);
    RVG_OK
}
extern "C" fn snapshot_save(
    h: Handle,
    w: SnapshotWrite,
    c: Handle,
    _: *mut c_char,
    _: usize,
) -> Status {
    let d = dev(h);
    if !d.trace.stopped.load(SeqCst) {
        return RVG_ERR_GPU;
    }
    let word = d.trace.value.load(SeqCst).to_le_bytes();
    d.inject_interrupt(InterruptAt::Save);
    // SAFETY: The borrowed writer and both byte spans are valid for these synchronous calls.
    if unsafe { w(c, word.as_ptr(), 4) && w(c, b"end".as_ptr(), 3) } {
        RVG_OK
    } else {
        RVG_ERR_HOST_RESOURCES
    }
}
extern "C" fn snapshot_load(
    h: Handle,
    r: SnapshotRead,
    c: Handle,
    _: *mut c_char,
    _: usize,
) -> Status {
    let t = &dev(h).trace;
    t.loads.fetch_add(1, SeqCst);
    let mut word = [0; 4];
    let mut end = [0; 3];
    // SAFETY: The adapter lends the reader synchronously and the stack buffer is writable.
    if !unsafe { r(c, word.as_mut_ptr(), 4) } {
        return RVG_ERR_INVALID_ARGUMENT;
    }
    // Deliberately mutate before the last read so a failed load needs real rollback.
    t.value.store(u32::from_le_bytes(word), SeqCst);
    // SAFETY: The same reader is live and end holds three writable bytes.
    if !unsafe { r(c, end.as_mut_ptr(), 3) }
        || end != *b"end"
        || t.reject_next_load.swap(false, SeqCst)
    {
        return RVG_ERR_INVALID_ARGUMENT;
    }
    t.stopped.store(false, SeqCst);
    dev(h).inject_interrupt(InterruptAt::Load);
    RVG_OK
}

pub fn api(trace: Arc<Trace>) -> RvgVtable {
    NEXT.set(Some(trace));
    RvgVtable {
        create,
        release,
        region,
        scanouts,
        scanouts_open,
        pool_range,
        pool_added,
        pool_removed,
        mmio_read,
        mmio_write_taking,
        doorbell_write,
        set_doorbell,
        reset,
        snapshot_check,
        quiesce,
        unquiesce,
        snapshot_save,
        snapshot_load,
    }
}
