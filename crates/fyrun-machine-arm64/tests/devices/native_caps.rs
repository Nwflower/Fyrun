use super::fixture;
use fyrun_machine_arm64::platform::{NativeArm64ReimsGpuBackend as Backend, gpu_abi::*};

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
    let mut cfg = fixture::config();
    cfg.enable_route_doorbell = enabled;
    let api = fixture::api(Arc::default());
    // SAFETY: The static fixture owns all mappings through release and exports the v1 ABI.
    let gpu = unsafe {
        Backend::from_static_with_native_extensions(api, ext, host, &cfg, Default::default())
    }
    .unwrap();
    (gpu, fixture::CALLBACKS.take().unwrap())
}

const _: () = {
    const fn layout<T>(size: usize) {
        assert!(size_of::<T>() == size);
        assert!(align_of::<T>() == 8);
    }
    layout::<RvgGraphicsDeviceConfig>(96);
    layout::<RvgGraphicsCallbacks>(80);
    layout::<RvgPersistentSuspendCaps>(16);
    layout::<RvgVramBudget>(24);
    layout::<RvgNativeWindowHooks>(48);
    assert!(offset_of!(RvgGraphicsCallbacks, route_doorbell) == 48);
    assert!(offset_of!(RvgGraphicsDeviceConfig, loads_snapshot) == 92);
    assert!(offset_of!(RvgPersistentSuspendCaps, persistent_suspend_reason) == 8);
    assert!(offset_of!(RvgVramBudget, device_local_usage_bytes) == 16);
    assert!(offset_of!(RvgNativeWindowHooks, exit_hotkey) == 40);
    assert!(size_of::<Bell>() == if cfg!(windows) { 8 } else { 4 });
};

// Run the same ABI contract through this machine’s constructor.
fyrun_testkit::native_gpu_contract!();
