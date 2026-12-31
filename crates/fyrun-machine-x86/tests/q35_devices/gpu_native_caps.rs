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

type RouteCall = (u64, DoorbellSite, u32, Option<NotifierHandle>);
#[derive(Default)]
struct Host {
    reject: AtomicBool,
    panic: AtomicBool,
    seen: Mutex<Vec<RouteCall>>,
}

impl ReimsGpuHost for Host {
    fn raise_interrupt(&self, _: u32) {}
    unsafe fn pool_add(&self, _: Gpa, _: NonNull<u8>, _: u64) {}
    fn pool_remove(&self, _: Gpa, _: u64) {}
    fn scanout_written(&self, _: u32, _: Option<ScanoutSpan>) -> bool {
        false
    }
    fn route_doorbell(
        &self,
        id: u64,
        site: DoorbellSite,
        ring: u32,
        bell: Option<NotifierHandle>,
    ) -> bool {
        self.seen.lock().unwrap().push((id, site, ring, bell));
        assert!(!self.panic.load(SeqCst), "injected route panic");
        !self.reject.load(SeqCst)
    }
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

#[test]
fn missing_exports_select_legacy_behavior() {
    let _guard = SERIAL.lock().unwrap();
    let lib = HostLibrary::open(if cfg!(windows) {
        "kernel32.dll"
    } else {
        "libc.so.6"
    })
    .unwrap();
    // SAFETY: This system module has no graphics symbols and remains loaded through use.
    let ext = unsafe { RvgNativeExtensions::load(&lib) };
    assert!(ext.abi_caps.is_none() && ext.set_native_hooks.is_none());
    let (gpu, cb) = create(Arc::default(), ext, true);
    assert_eq!(cb.route_doorbell.is_some(), cfg!(target_os = "linux"));
    assert_eq!(gpu.vram_budget(), VramBudget::default());
    assert_eq!(
        gpu.persistent_suspend_caps(),
        PersistentSuspendCaps {
            supported: false,
            reason: Some("legacy reims_vgpu DLL lacks suspend capability probe".into())
        }
    );
    assert_eq!(
        gpu.set_native_fullscreen(0, true),
        Err(VmmError::Unsupported("native fullscreen control"))
    );
    assert_eq!(
        gpu.set_exit_hotkey("Esc"),
        Err(VmmError::Unsupported("native exit hotkey"))
    );
    assert_eq!(gpu.native_window_handle(0), None);
}

extern "C" fn caps() -> u64 {
    RVG_ABI_CAP_WIN32_ROUTE_DOORBELL_HANDLE
        | RVG_ABI_CAP_VRAM_BUDGET
        | RVG_ABI_CAP_PERSISTENT_SUSPEND_CAPS
        | RVG_ABI_CAP_NATIVE_WINDOW_HOOKS
}
extern "C" fn budget(_: *const c_void, out: *mut RvgVramBudget) -> Status {
    // SAFETY: Adapter lends a writable aligned reply for this call only.
    let out = unsafe { &mut *out };
    if out.struct_size != 24 {
        return RVG_ERR_INVALID_ARGUMENT;
    }
    out.supported = 1;
    out.device_local_budget_bytes = 12 << 30;
    out.device_local_usage_bytes = 7 << 30;
    RVG_OK
}
extern "C" fn suspend(_: *const c_void, out: *mut RvgPersistentSuspendCaps) -> Status {
    // SAFETY: Adapter lends a writable reply and the reason is a static C string.
    let out = unsafe { &mut *out };
    if out.struct_size != 16 {
        return RVG_ERR_INVALID_ARGUMENT;
    }
    out.persistent_suspend_reason = c"driver policy".as_ptr();
    RVG_OK
}
extern "C" fn window(_: *const c_void, display: u32, kind: *mut u32) -> Handle {
    // SAFETY: Adapter lends an aligned kind output for this call.
    unsafe { kind.write(if display == 0 { 1 } else { display }) };
    if display == 0 {
        ptr::null_mut()
    } else {
        ptr::without_provenance_mut(1 << 36)
    }
}
extern "C" fn fullscreen(_: Handle, display: u32, enabled: u8) -> i32 {
    i32::from((display, enabled) != (2, 1))
}
extern "C" fn hotkey(_: Handle, chord: *const c_char) -> i32 {
    // SAFETY: The adapter lends a terminated string until this function returns.
    let text = unsafe { CStr::from_ptr(chord) };
    i32::from(text != c"Ctrl+Esc")
}
fn extensions() -> RvgNativeExtensions {
    RvgNativeExtensions {
        abi_caps: Some(caps),
        vram_budget: Some(budget),
        persistent_suspend_caps: Some(suspend),
        set_fullscreen: Some(fullscreen),
        set_exit_hotkey: Some(hotkey),
        window_handle: Some(window),
        set_native_hooks: None,
    }
}

#[test]
fn probes_controls_and_window_ids() {
    let _guard = SERIAL.lock().unwrap();
    let (gpu, cb) = create(Arc::default(), extensions(), false);
    assert!(cb.route_doorbell.is_none());
    assert_eq!(
        gpu.vram_budget(),
        VramBudget {
            supported: true,
            device_local_budget_bytes: 12 << 30,
            device_local_usage_bytes: 7 << 30
        }
    );
    assert_eq!(
        gpu.persistent_suspend_caps(),
        PersistentSuspendCaps {
            supported: false,
            reason: Some("driver policy".into())
        }
    );
    gpu.set_native_fullscreen(2, true).unwrap();
    assert!(gpu.set_native_fullscreen(2, false).is_err());
    gpu.set_exit_hotkey("Ctrl+Esc").unwrap();
    assert!(matches!(
        gpu.set_exit_hotkey("Ctrl+Esc\0ignored"),
        Err(VmmError::InvalidConfig(_))
    ));
    assert!(gpu.set_exit_hotkey("unknown").is_err());
    for (display, kind) in [
        (1, NativeWindowHandleKind::Win32Hwnd),
        (2, NativeWindowHandleKind::WaylandSurface),
        (3, NativeWindowHandleKind::X11Window),
    ] {
        assert_eq!(
            gpu.native_window_handle(display),
            Some(NativeWindowHandle { kind, raw: 1 << 36 })
        );
    }
    assert_eq!(gpu.native_window_handle(0), None);
    assert_eq!(gpu.native_window_handle(4), None);
}

#[test]
fn window_errors_preserve_signed_status() {
    extern "C" fn rejected(_: Handle, _: u32, _: u8) -> i32 {
        -1
    }
    extern "C" fn invalid(_: Handle, _: *const c_char) -> i32 {
        -42
    }
    let _guard = SERIAL.lock().unwrap();
    let (gpu, _) = create(
        Arc::default(),
        RvgNativeExtensions {
            set_fullscreen: Some(rejected),
            set_exit_hotkey: Some(invalid),
            ..Default::default()
        },
        false,
    );
    assert!(
        gpu.set_native_fullscreen(0, true)
            .unwrap_err()
            .to_string()
            .contains("(-1)")
    );
    assert!(
        gpu.set_exit_hotkey("Esc")
            .unwrap_err()
            .to_string()
            .contains("(-42)")
    );
}

#[test]
fn supported_suspend_accepts_a_null_reason() {
    extern "C" fn supported(_: *const c_void, out: *mut RvgPersistentSuspendCaps) -> Status {
        // SAFETY: The adapter supplies a writable v1 output for this call.
        unsafe { (*out).persistent_suspend_supported = 1 };
        RVG_OK
    }
    let _guard = SERIAL.lock().unwrap();
    let (gpu, _) = create(
        Arc::default(),
        RvgNativeExtensions {
            persistent_suspend_caps: Some(supported),
            ..Default::default()
        },
        true,
    );
    assert_eq!(
        gpu.persistent_suspend_caps(),
        PersistentSuspendCaps {
            supported: true,
            reason: None
        }
    );
}

#[test]
fn unrelated_bits_and_invalid_probe_results_fail_closed() {
    extern "C" fn other() -> u64 {
        !RVG_ABI_CAP_WIN32_ROUTE_DOORBELL_HANDLE
    }
    extern "C" fn failed(_: *const c_void, out: *mut RvgPersistentSuspendCaps) -> Status {
        // SAFETY: The adapter supplies writable storage, ignored on failed status.
        unsafe { (*out).persistent_suspend_supported = 1 };
        RVG_ERR_GPU
    }
    extern "C" fn wrong_size(_: *const c_void, out: *mut RvgVramBudget) -> Status {
        // SAFETY: The adapter supplies a full writable output for this call.
        unsafe {
            (*out).struct_size = 16;
            (*out).supported = 1;
        }
        RVG_OK
    }
    let _guard = SERIAL.lock().unwrap();
    let (gpu, cb) = create(
        Arc::default(),
        RvgNativeExtensions {
            abi_caps: Some(other),
            persistent_suspend_caps: Some(failed),
            vram_budget: Some(wrong_size),
            ..Default::default()
        },
        true,
    );
    assert_eq!(cb.route_doorbell.is_some(), cfg!(target_os = "linux"));
    assert_eq!(gpu.vram_budget(), VramBudget::default());
    let reply = gpu.persistent_suspend_caps();
    assert!(!reply.supported && reply.reason.unwrap().contains("failed (4)"));
    assert!(gpu.set_exit_hotkey("Esc").is_err());
}

#[cfg(windows)]
mod win32 {
    use super::*;
    use fyrun_host::{HostEvent, WaitOutcome};

    // SAFETY: These are the Kernel32 signatures for HANDLE, BOOL and DWORD.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetEvent(event: Handle) -> i32;
        fn GetHandleInformation(event: Handle, flags: *mut u32) -> i32;
    }
    fn raw(event: &HostEvent) -> Handle {
        let NotifierHandle::WindowsEvent(raw) = event.notifier_handle() else {
            panic!("expected an Event")
        };
        raw as Handle
    }
    fn open(handle: Handle) -> bool {
        let mut flags = 0;
        // SAFETY: GetHandleInformation validates the opaque value and writes one DWORD on success.
        unsafe { GetHandleInformation(handle, &mut flags) != 0 }
    }
    fn signal(handle: Handle, event: &HostEvent) {
        // SAFETY: The accepted duplicate remains live while no route change is in progress.
        assert_ne!(unsafe { SetEvent(handle) }, 0);
        assert_eq!(event.try_wait().unwrap(), WaitOutcome::Signaled);
    }
    fn last(host: &Host, expected_id: u64) -> Handle {
        let seen = host.seen.lock().unwrap();
        let &(id, site, ring, Some(NotifierHandle::WindowsEvent(value))) = seen.last().unwrap()
        else {
            panic!("expected an Event route")
        };
        assert_eq!((id, site, ring), (expected_id, DoorbellSite::Page(2), 3));
        value as Handle
    }
    #[test]
    fn accepted_duplicate_survives_refusals_and_retires_after_acceptance() {
        let _guard = SERIAL.lock().unwrap();
        let host = Arc::new(Host::default());
        let (gpu, cb) = create(host.clone(), extensions(), true);
        let first = HostEvent::new().unwrap();
        let second = HostEvent::new().unwrap();
        let route = cb.route_doorbell.unwrap();
        // SAFETY: Registered cookie and borrowed events or NULL, no device access on late calls.
        let change = |event| unsafe { route(cb.ctx, 17, 2, 3, event) };
        assert!(change(raw(&first)));
        let old = last(&host, 17);
        assert_ne!(old, raw(&first));
        signal(old, &first);

        host.reject.store(true, SeqCst);
        assert!(!change(raw(&second)));
        let rejected = last(&host, 17);
        assert_ne!(old, rejected);
        assert!(!open(rejected));
        assert!(!change(ptr::null_mut()));
        assert_eq!(host.seen.lock().unwrap().last().unwrap().3, None);
        signal(old, &first);

        host.reject.store(false, SeqCst);
        assert!(change(raw(&second)));
        let new = last(&host, 17);
        assert!(!open(old));
        signal(new, &second);
        assert!(change(ptr::null_mut()));
        assert!(!open(new));
        assert!(change(raw(&first)));
        let orphan = last(&host, 17);
        drop(first);
        assert!(open(orphan));
        drop(gpu);
        assert!(!open(orphan));
        assert!(open(raw(&second)));
        assert!(!change(ptr::null_mut()));
    }

    #[test]
    fn match_replacement_retires_the_old_id_only_after_acceptance() {
        let _guard = SERIAL.lock().unwrap();
        let host = Arc::new(Host::default());
        let (_gpu, cb) = create(host.clone(), extensions(), true);
        let first = HostEvent::new().unwrap();
        let second = HostEvent::new().unwrap();
        let route = cb.route_doorbell.unwrap();
        // SAFETY: Both events and the callback registration outlive each call. NULL revokes.
        let change = |id, event| unsafe { route(cb.ctx, id, 2, 3, event) };
        assert!(change(17, raw(&first)));
        let old = last(&host, 17);

        host.reject.store(true, SeqCst);
        assert!(!change(18, raw(&second)));
        assert!(!open(last(&host, 18)));
        signal(old, &first);

        host.reject.store(false, SeqCst);
        assert!(change(19, raw(&second)));
        let current = last(&host, 19);
        assert!(!open(old));
        // A late revoke of the superseded ID must not close its replacement.
        assert!(change(17, ptr::null_mut()));
        signal(current, &second);
        assert!(change(19, ptr::null_mut()));
        assert!(!open(current));
    }

    #[test]
    fn invalid_page_and_panicking_host_do_not_escape_the_callback() {
        let _guard = SERIAL.lock().unwrap();
        let host = Arc::new(Host::default());
        let (gpu, cb) = create(host.clone(), extensions(), true);
        let event = HostEvent::new().unwrap();
        let route = cb.route_doorbell.unwrap();
        // SAFETY: The event and registration span both synchronous callbacks.
        let change = |page| unsafe { route(cb.ctx, 17, page, 3, raw(&event)) };
        assert!(!change(256));
        // SAFETY: The adapter rejects INVALID_HANDLE_VALUE before calling the OS or host.
        assert!(!unsafe { route(cb.ctx, 17, 2, 3, ptr::without_provenance_mut(usize::MAX)) });
        assert!(host.seen.lock().unwrap().is_empty());
        gpu.snapshot_check().unwrap();
        host.panic.store(true, SeqCst);
        assert!(!change(2));
        assert!(!open(last(&host, 17)));
        assert!(gpu.snapshot_check().is_err());
        assert!(gpu.reset().is_err());
    }
}
