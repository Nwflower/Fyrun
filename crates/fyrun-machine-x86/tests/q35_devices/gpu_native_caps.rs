use crate::common::gpu_mock as fixture;
use fyrun_machine_x86::{NativeGpuOptions, NativeReimsGpuBackend as Backend, gpu_abi::*};
use fyrun_types::{DisplayMode, GuestArch, ReimsGpuConfig};

use fyrun_gpu_reims::{
    DoorbellSite, NativeWindowHandle, NativeWindowHandleKind, PersistentSuspendCaps,
    ReimsGpuBackend, ReimsGpuHost, ScanoutSpan, VramBudget,
};
use fyrun_host::HostLibrary;
use fyrun_types::{Gpa, NotifierHandle, VmmError};
use std::{
    ffi::{CStr, c_char, c_void},
    mem::offset_of,
    ptr::{self, NonNull},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
};

static SERIAL: Mutex<()> = Mutex::new(());

fn create(
    host: Arc<Host>,
    ext: RvgNativeExtensions,
    enabled: bool,
) -> (Backend, RvgGraphicsCallbacks) {
    let lib = Arc::new(
        HostLibrary::open(if cfg!(windows) {
            "kernel32.dll"
        } else {
            "libc.so.6"
        })
        .unwrap(),
    );
    let trace = fixture::Trace::new(&lib);
    let cfg = ReimsGpuConfig {
        guest_arch: GuestArch::X86_64,
        displays: vec![
            DisplayMode {
                width: 640,
                height: 480,
                refresh_hz: 60
            };
            2
        ],
        pool_base: Gpa(fixture::BASE),
        pool_size: 2 << 20,
        enable_dirty_scanout_watch: true,
        enable_route_doorbell: enabled,
    };
    let opts = NativeGpuOptions {
        connected_displays: 1,
        loads_snapshot: true,
    };
    // SAFETY: The static fixture owns all mappings through release and exports the v1 ABI.
    let gpu = unsafe {
        Backend::from_static_with_native_extensions(fixture::api(), ext, host, &cfg, opts)
    }
    .unwrap();
    assert_eq!(trace.pool.len(), 65536);
    assert_eq!(
        trace.route.load(SeqCst) + trace.dirty.load(SeqCst) + trace.interrupts.load(SeqCst),
        0
    );
    (gpu, fixture::TABLE.take().unwrap())
}

#[test]
fn layouts_preserve_create_abi() {
    fn layout<T>(size: usize) {
        assert_eq!(size_of::<T>(), size);
        assert_eq!(align_of::<T>(), 8);
    }
    layout::<RvgGraphicsDeviceConfig>(96);
    layout::<RvgGraphicsCallbacks>(80);
    layout::<RvgPersistentSuspendCaps>(16);
    layout::<RvgVramBudget>(24);
    layout::<RvgNativeWindowHooks>(48);
    assert_eq!(offset_of!(RvgGraphicsCallbacks, route_doorbell), 48);
    assert_eq!(offset_of!(RvgGraphicsDeviceConfig, loads_snapshot), 92);
    assert_eq!(
        offset_of!(RvgPersistentSuspendCaps, persistent_suspend_reason),
        8
    );
    assert_eq!(offset_of!(RvgVramBudget, device_local_usage_bytes), 16);
    assert_eq!(offset_of!(RvgNativeWindowHooks, exit_hotkey), 40);
    assert_eq!(size_of::<Bell>(), if cfg!(windows) { 8 } else { 4 });
}

// Run the same ABI contract through this machine’s constructor.
fyrun_testkit::native_gpu_contract!();
