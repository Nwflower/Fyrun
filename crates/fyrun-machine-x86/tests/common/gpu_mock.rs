//! In-process C device. No pointers into the temporary create config escape.
use fyrun_gpu_reims::{BAR2_REGION_SIZE, BAR5_SIZE};
use fyrun_host::{HostLibrary, SharedRegion};
use fyrun_machine_x86::gpu_abi::*;
use std::{
    cell::Cell,
    ffi::{c_char, c_void},
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicU32, Ordering::SeqCst},
    },
};

pub const BASE: u64 = 8 << 30;
pub struct Trace {
    pub mapping: SharedRegion,
    pub pool: SharedRegion,
    pub module: Weak<HostLibrary>,
    pub value: AtomicU32,
    pub bell: AtomicU32,
    pub control: AtomicBool,
    pub resets: AtomicU32,
    pub added: AtomicBool,
    pub removed: AtomicBool,
    pub released: AtomicBool,
    pub interrupts: AtomicU32,
    pub dirty: AtomicU32,
    pub route: AtomicU32,
}
impl Trace {
    pub fn new(module: &Arc<HostLibrary>) -> Arc<Self> {
        let trace = Arc::new(Self {
            mapping: SharedRegion::new((BAR2_REGION_SIZE + BAR5_SIZE) as usize).unwrap(),
            pool: SharedRegion::new(65536).unwrap(),
            module: Arc::downgrade(module),
            value: Default::default(),
            bell: Default::default(),
            control: Default::default(),
            resets: Default::default(),
            added: Default::default(),
            removed: Default::default(),
            released: Default::default(),
            interrupts: Default::default(),
            dirty: Default::default(),
            route: Default::default(),
        });
        NEXT.set(Some(trace.clone()));
        trace
    }
}
thread_local! {
 static NEXT:Cell<Option<Arc<Trace>>>=const{Cell::new(None)};
 pub static TABLE:Cell<Option<RvgGraphicsCallbacks>>=const{Cell::new(None)};
}
struct Fake(Arc<Trace>, RvgGraphicsCallbacks);
fn instance<'a>(h: *const c_void) -> &'a Fake {
    // SAFETY: Only called by the fixture ABI on the Box from create before release.
    unsafe { &*h.cast::<Fake>() }
}
extern "C" fn create(config: *const RvgGraphicsDeviceConfig, out: *mut Handle) -> Status {
    if config.is_null() || out.is_null() {
        return RVG_ERR_INVALID_ARGUMENT;
    }
    // SAFETY: The adapter supplies the exact aligned C input for this call.
    let cfg = unsafe { &*config };
    if cfg.struct_size != 96
        || cfg.callbacks.is_null()
        || cfg.display_count != 2
        || cfg.connected_displays != 1
        || cfg.headless_modes.is_null()
        || cfg.pool_physical_address != BASE
        || cfg.pool_physical_length != 2 << 20
        || cfg.guest_arch != 0
        || cfg.loads_snapshot != 1
    {
        return RVG_ERR_INVALID_ARGUMENT;
    }
    // SAFETY: The callbacks and two modes live through create and are copied.
    let (cb, mode) = unsafe { (*cfg.callbacks, *cfg.headless_modes.add(1)) };
    if cb.struct_size != 80 || cb.ctx.is_null() || mode.x != 640 || mode.y != 480 {
        return RVG_ERR_INVALID_ARGUMENT;
    }
    let Some(trace) = NEXT.take() else {
        return RVG_ERR_HOST_RESOURCES;
    };
    TABLE.set(Some(cb));
    // SAFETY: The writable out slot receives the sole owned handle.
    unsafe { out.write(Box::into_raw(Box::new(Fake(trace, cb))).cast()) }
    RVG_OK
}
extern "C" fn release(h: Handle) {
    // SAFETY: Adapter returns exactly the Box allocated by create, once.
    let dev = unsafe { Box::from_raw(h.cast::<Fake>()) };
    if let Some(raise) = dev.1.raise_interrupt {
        // SAFETY: Test a final native interrupt before release returns.
        unsafe { raise(dev.1.ctx, 0) }
    }
    dev.0
        .released
        .store(dev.0.module.upgrade().is_some(), SeqCst);
}
extern "C" fn region(h: *const c_void, size: *mut u64) -> Handle {
    // SAFETY: The adapter lends an aligned writable size out-pointer.
    unsafe { size.write(BAR2_REGION_SIZE) }
    instance(h).0.mapping.as_ptr().cast()
}
extern "C" fn scanouts(h: *const c_void, size: *mut u64) -> Handle {
    // SAFETY: The adapter lends an aligned writable size out-pointer.
    unsafe { size.write(BAR5_SIZE) }
    instance(h)
        .0
        .mapping
        .as_ptr()
        .wrapping_add(BAR2_REGION_SIZE as usize)
        .cast()
}
extern "C" fn scanouts_open(_: *const c_void) -> u32 {
    1
}
extern "C" fn pool_range(_: *const c_void, size: *mut u64) -> u64 {
    // SAFETY: The adapter lends an aligned writable length out-pointer.
    unsafe { size.write(2 << 20) }
    BASE
}
extern "C" fn pool_added(h: Handle, gpa: u64) -> Status {
    instance(h).0.added.store(gpa == BASE, SeqCst);
    RVG_OK
}
extern "C" fn pool_removed(h: Handle, gpa: u64) -> Status {
    instance(h).0.removed.store(gpa == BASE, SeqCst);
    RVG_OK
}
extern "C" fn mmio_read(h: Handle, off: u64) -> u32 {
    if off == 32 {
        instance(h).0.value.load(SeqCst)
    } else {
        0
    }
}
extern "C" fn mmio_write_taking(h: Handle, off: u64, val: u32) {
    let d = instance(h);
    if off == 32 {
        d.0.value.store(val, SeqCst);
        if let Some(raise) = d.1.raise_interrupt {
            // SAFETY: Synchronous reentry with the registered opaque context.
            unsafe { raise(d.1.ctx, 0) }
        }
    }
}
extern "C" fn doorbell_write(h: Handle, off: u64, val: u32) {
    if off == 16384 {
        instance(h).0.bell.store(val, SeqCst)
    }
}
extern "C" fn set_doorbell(h: Handle, b: Bell) -> Status {
    #[cfg(windows)]
    let valid = !b.is_null();
    #[cfg(target_os = "linux")]
    let valid = b >= 0;
    instance(h).0.control.store(valid, SeqCst);
    RVG_OK
}
extern "C" fn reset(h: Handle) {
    instance(h).0.resets.fetch_add(1, SeqCst);
}
extern "C" fn snapshot_check(_: *const c_void, _: *mut c_char, n: usize) -> Status {
    if n == 1024 {
        RVG_OK
    } else {
        RVG_ERR_INVALID_ARGUMENT
    }
}
extern "C" fn quiesce(h: Handle, p: *mut c_char, n: usize) -> Status {
    snapshot_check(h, p, n)
}
extern "C" fn unquiesce(_: Handle) -> Status {
    RVG_OK
}
extern "C" fn snapshot_save(
    _: Handle,
    write: SnapshotWrite,
    ctx: Handle,
    _: *mut c_char,
    _: usize,
) -> Status {
    // SAFETY: C borrows the adapter stream synchronously with two readable bytes.
    if unsafe { write(ctx, b"ok".as_ptr(), 2) } {
        RVG_OK
    } else {
        RVG_ERR_HOST_RESOURCES
    }
}
extern "C" fn snapshot_load(
    _: Handle,
    read: SnapshotRead,
    ctx: Handle,
    _: *mut c_char,
    _: usize,
) -> Status {
    let mut data = [0; 2];
    // SAFETY: C lends exactly two writable bytes during synchronous load.
    if unsafe { read(ctx, data.as_mut_ptr(), 2) } && data == *b"ok" {
        RVG_OK
    } else {
        RVG_ERR_INVALID_ARGUMENT
    }
}
pub fn api() -> RvgVtable {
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
