//! Exercise the ARM64 PCI creation path with a synchronous native-window producer.
use super::fixture;
mod input;

use fyrun_control::protocol::{CAP_INPUT_HOTKEY, CAP_VM_LOAD_STATE, ControlEvent};
use fyrun_host::window::ExitHotkeySpec;
use fyrun_machine_arm64::platform::{
    Arm64ControlHandler, Arm64Machine, Arm64MachineBackends, Arm64MachineConfig,
    NativeArm64GpuLibrary, NativeArm64GpuOptions, RAM_BASE, gpu_abi::*, gpu_window::NativeWindow,
};
use std::{
    cell::{Cell, RefCell},
    ffi::{CStr, c_char},
    mem::offset_of,
    sync::{Arc, OnceLock, atomic::Ordering::SeqCst},
};

static ORIGINAL: OnceLock<RvgVtable> = OnceLock::new();

thread_local! {
    static ORDER: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
    static BOUND: Cell<bool> = const { Cell::new(false) };
    static DELEGATE: Cell<Option<RvgVtable>> = const { Cell::new(None) };
    static CALLBACKS: Cell<Option<RvgWindowCallbacks>> = const { Cell::new(None) };
    static HOOKS: Cell<Option<RvgNativeWindowHooks>> = const { Cell::new(None) };
    static OBSERVED: Cell<Option<(u16, u16)>> = const { Cell::new(None) };
    static CALLS: Cell<u32> = const { Cell::new(0) };
}

const _: () = {
    assert!(size_of::<RvgWindowConfig>() == 24);
    assert!(offset_of!(RvgWindowConfig, callbacks) == 8);
    assert!(offset_of!(RvgWindowConfig, mode_width) == 16);
    assert!(offset_of!(RvgWindowConfig, ratio_height) == 22);
    assert!(size_of::<RvgWindowCallbacks>() == 56);
    assert!(offset_of!(RvgWindowCallbacks, close) == 32);
    assert!(offset_of!(RvgWindowCallbacks, resume) == 48);
    assert!(size_of::<RvgGraphicsDeviceConfig>() == 96);
    assert!(offset_of!(RvgGraphicsDeviceConfig, window) == 16);
    assert!(offset_of!(RvgGraphicsDeviceConfig, connected_displays) == 88);
};

extern "C" fn create(raw: *const RvgGraphicsDeviceConfig, out: *mut Handle) -> Status {
    // SAFETY: The binding lends a fully initialized config and its nested inputs for create.
    let c = unsafe { &*raw };
    if c.struct_size != 96
        || c.display_count != 1
        || c.connected_displays != 0
        || !c.display_windows.is_null()
    {
        return RVG_ERR_INVALID_ARGUMENT;
    }
    if !c.window.is_null() {
        // SAFETY: A non-null window and callbacks are aligned live sized input tables.
        let w = unsafe { &*c.window };
        if w.struct_size != 24 || w.callbacks.is_null() || w.ratio_width != 0 || w.ratio_height != 0
        {
            return RVG_ERR_INVALID_ARGUMENT;
        }
        // SAFETY: Copy the borrowed table, keeping only its opaque cookie and static callbacks.
        let cb = unsafe { *w.callbacks };
        if cb.struct_size != 56 || cb.ctx.is_null() || cb.close.is_none() {
            return RVG_ERR_INVALID_ARGUMENT;
        }
        BOUND.set(c.loads_snapshot == 0);
        OBSERVED.set(Some((w.mode_width, w.mode_height)));
        CALLBACKS.set(Some(cb));
    }
    let Some(api) = DELEGATE.take() else {
        return RVG_ERR_INVALID_ARGUMENT;
    };
    // The shared BAR fixture validates its own fixed headless dimensions.
    let mode = RvgDisplayCoord { x: 1280, y: 720 };
    let adapted = RvgGraphicsDeviceConfig {
        headless_modes: &mode,
        ..*c
    };
    // SAFETY: All original input pointers and the fixture mode remain live through create.
    unsafe { (api.create)(&adapted, out) }
}

extern "C" fn release(h: Handle) {
    ORDER.with_borrow_mut(|v| v.push("release"));
    if let Some(api) = ORIGINAL.get() {
        // SAFETY: Exactly the handle returned by the original fixture's create.
        unsafe { (api.release)(h) }
    }
}

extern "C" fn install(_: Handle, h: *const RvgNativeWindowHooks) -> Status {
    if h.is_null() {
        ORDER.with_borrow_mut(|v| v.push("remove"));
        HOOKS.set(None);
        // Simulate a close already in flight during removal.
        if let Some(cb) = CALLBACKS.get()
            && let Some(close) = cb.close
        {
            // SAFETY: The producer retains a copied function and opaque cookie.
            unsafe { close(cb.ctx) }
        }
        return RVG_OK;
    }
    ORDER.with_borrow_mut(|v| v.push("install"));
    // SAFETY: The VMM lends a complete table until registration returns.
    let hooks = unsafe { &*h };
    if hooks.struct_size != 48 || CALLBACKS.get().is_none_or(|c| c.ctx != hooks.ctx) {
        return RVG_ERR_INVALID_ARGUMENT;
    }
    let Some(f) = hooks.window_created else {
        return RVG_ERR_INVALID_ARGUMENT;
    };
    if BOUND.get() {
        // SAFETY: The registration is already live, handle is an opaque HWND token.
        unsafe { f(hooks.ctx, 0, 1, std::ptr::without_provenance_mut(42)) };
    }
    HOOKS.set(Some(RvgNativeWindowHooks { ..*hooks }));
    CALLS.set(1);
    RVG_OK
}

extern "C" fn fullscreen(_: Handle, display: u32, enabled: u8) -> i32 {
    ORDER.with_borrow_mut(|v| v.push("fullscreen"));
    if !BOUND.get() {
        return -2;
    }
    if display != 0 || enabled != 1 || CALLS.get() != 1 {
        return -1;
    }
    HOOKS.with(|slot| {
        let Some(h) = slot.take() else { return -1 };
        let (Some(full), Some(frame)) = (h.fullscreen_changed, h.first_frame) else {
            return -1;
        };
        // SAFETY: Live registered callbacks, synchronous delivery for display 0.
        unsafe {
            full(h.ctx, 0, 1);
            frame(h.ctx, 0, 1920, 1080);
            frame(h.ctx, 0, 127, 45);
        }
        slot.set(Some(h));
        CALLS.set(2);
        0
    })
}
extern "C" fn hotkey(_: Handle, chord: *const c_char) -> i32 {
    ORDER.with_borrow_mut(|v| v.push("hotkey"));
    // SAFETY: The adapter lends a terminated string during this call.
    if CALLS.get() != 2 || unsafe { CStr::from_ptr(chord) } != c"Ctrl+F12" {
        return -1;
    }
    CALLS.set(3);
    0
}

fn machine(
    trace: Arc<fixture::Trace>,
    window: Option<Arc<NativeWindow>>,
    extensions: RvgNativeExtensions,
    mask: u32,
) -> Result<Arc<Arm64Machine>, fyrun_types::VmmError> {
    with_options(
        trace,
        window,
        extensions,
        NativeArm64GpuOptions {
            connected_displays: mask,
            loads_snapshot: false,
        },
    )
}

fn with_options(
    trace: Arc<fixture::Trace>,
    window: Option<Arc<NativeWindow>>,
    extensions: RvgNativeExtensions,
    options: NativeArm64GpuOptions,
) -> Result<Arc<Arm64Machine>, fyrun_types::VmmError> {
    ORDER.with_borrow_mut(Vec::clear);
    OBSERVED.set(None);
    CALLBACKS.set(None);
    CALLS.set(0);
    let mut api = fixture::api(trace);
    ORIGINAL.get_or_init(|| api);
    DELEGATE.set(Some(api));
    api.create = create;
    api.release = release;
    api.snapshot_load = load;
    api.reset = reset;
    // SAFETY: The fixture and its extensions use the same live device and static ABI.
    let mut binding = unsafe {
        NativeArm64GpuLibrary::from_static_vtable(api, options).with_native_extensions(extensions)
    };
    if extensions.set_fullscreen.is_some() {
        binding.display = Some((1600, 900));
    }
    binding.window = window;
    let cfg = Arm64MachineConfig::new(RAM_BASE, 16 << 20)
        .with_pool_room(fixture::POOL, fixture::config().pool_size);
    let backends = Arm64MachineBackends {
        native_gpu: Some(binding),
        ..Default::default()
    };
    Arm64Machine::new_with_backends(cfg, backends).map(Arc::new)
}

#[test]
fn events_replay_hotkey_and_close_reach_control_and_wake() {
    let trace = Arc::new(fixture::Trace::default());
    let window = NativeWindow::new(
        true,
        Some(ExitHotkeySpec::parse("control+f12").unwrap()),
        true,
    );
    let ext = RvgNativeExtensions {
        set_native_hooks: Some(install),
        set_fullscreen: Some(fullscreen),
        set_exit_hotkey: Some(hotkey),
        ..Default::default()
    };
    let m = machine(trace.clone(), Some(window.clone()), ext, 0).unwrap();
    assert_eq!(OBSERVED.get(), Some((1600, 900)));
    assert_eq!(CALLS.get(), 3);
    window.attach_machine(&m);
    let ctrl = window.control(Arc::new(Arm64ControlHandler::new(m.clone())));
    assert!(ctrl.capabilities().iter().any(|c| c == CAP_INPUT_HOTKEY));
    assert!(ctrl.capabilities().iter().any(|c| c == CAP_VM_LOAD_STATE));
    let (state, generation) = ctrl.display_window_snapshot().unwrap();
    assert_eq!(generation, Some(1));
    assert_eq!(ctrl.display_window_state(), Some(state.clone()));
    assert!(state.window_created && state.fullscreen);
    assert_eq!(state.hwnd, Some(42));
    let h = HOOKS.take().unwrap();
    let c = CALLBACKS.get().unwrap();
    // SAFETY: Copied table with registered callback functions and an opaque live cookie.
    unsafe { h.exit_hotkey.unwrap()(h.ctx, 0) };
    let (events, next) = ctrl.events_since(0);
    assert_eq!(events.len(), 4);
    assert!(
        matches!(&events[2], ControlEvent::DisplayFirstFrameGen { window_gen: 1, event }
            if event.fullscreen_presented && event.width == 1920 && event.height == 1080)
    );
    assert!(matches!(&events[3], ControlEvent::InputHotkey(k)
            if k.hotkey == "Ctrl+F12" && k.action == "native_exit_menu"));
    assert!(!m.wake().is_stopped());
    // SAFETY: A live window may notify the host of confirmed close.
    unsafe { c.close.unwrap()(c.ctx) };
    assert_eq!(ctrl.stop_reason(), Some("shutdown"));
    assert!(m.wake().is_stopped());
    assert!(
        matches!(&ctrl.events_since(next).0[..], [ControlEvent::DisplayWindowState(s)]
            if !s.window_created && s.hwnd.is_none())
    );
    drop(ctrl);
    drop(m);
    assert!(trace.released.load(SeqCst));
    assert_eq!(
        ORDER.take(),
        ["install", "fullscreen", "hotkey", "remove", "release"]
    );
}

#[test]
fn headless_legacy_and_late_close() {
    let m = machine(Arc::default(), None, Default::default(), 0).unwrap();
    assert!(OBSERVED.get().is_none());
    drop(m);
    assert!(machine(Arc::default(), None, Default::default(), 1).is_err());
    assert!(DELEGATE.get().is_some());
    let window = NativeWindow::new(false, None, false);
    let m = machine(Arc::default(), Some(window.clone()), Default::default(), 0).unwrap();
    assert_eq!(OBSERVED.get(), Some((1280, 720)));
    let cb = CALLBACKS.get().unwrap();
    drop(m);
    // SAFETY: The producer may call after release with its copied opaque cookie.
    unsafe { cb.close.unwrap()(cb.ctx) };
    assert!(!window.shutdown_requested());
}

#[test]
fn unsupported_option_and_hook_error_clean_up() {
    let w = NativeWindow::new(true, None, false);
    assert!(machine(Arc::default(), Some(w), Default::default(), 0).is_err());
    assert!(DELEGATE.get().is_some());
    extern "C" fn reject(_: Handle, _: *const RvgNativeWindowHooks) -> Status {
        RVG_ERR_GPU
    }
    let t = Arc::new(fixture::Trace::default());
    let ext = RvgNativeExtensions {
        set_native_hooks: Some(reject),
        ..Default::default()
    };
    let w = NativeWindow::new(false, None, false);
    assert!(machine(t.clone(), Some(w), ext, 0).is_err());
    assert!(t.released.load(SeqCst));
}

#[test]
fn unmanaged_hotkey_before_wake_attachment_is_latched() {
    let window = NativeWindow::new(
        true,
        Some(ExitHotkeySpec::parse("Ctrl+F12").unwrap()),
        false,
    );
    let ext = RvgNativeExtensions {
        set_native_hooks: Some(install),
        set_fullscreen: Some(fullscreen),
        set_exit_hotkey: Some(hotkey),
        ..Default::default()
    };
    let m = machine(Arc::default(), Some(window.clone()), ext, 0).unwrap();
    let h = HOOKS.take().unwrap();
    // SAFETY: The native device is live and owns this copied callback cookie.
    unsafe { h.exit_hotkey.unwrap()(h.ctx, 0) };
    assert!(window.shutdown_requested());
    assert!(!m.wake().is_stopped());
    window.attach_machine(&m);
    assert!(m.wake().is_stopped());
}

extern "C" fn load(
    h: Handle,
    read: SnapshotRead,
    ctx: Handle,
    why: *mut c_char,
    len: usize,
) -> Status {
    let Some(api) = ORIGINAL.get() else {
        return RVG_ERR_GPU;
    };
    // SAFETY: All synchronous arguments are passed through to the original fixture.
    let code = unsafe { (api.snapshot_load)(h, read, ctx, why, len) };
    if code == RVG_OK {
        ORDER.with_borrow_mut(|v| v.push("load"));
        BOUND.set(true);
    }
    code
}

extern "C" fn reset(h: Handle) {
    if let Some(api) = ORIGINAL.get() {
        // SAFETY: The same live native fixture owns h.
        unsafe { (api.reset)(h) }
    }
    if let Some(hooks) = HOOKS.take() {
        if let Some(frame) = hooks.first_frame {
            // SAFETY: Deliver synchronously while reset still holds the device.
            unsafe { frame(hooks.ctx, 0, 1024, 768) }
        }
        HOOKS.set(Some(hooks));
    }
}

#[test]
fn fullscreen_waits_for_committed_restore_and_a_bound_window() {
    let window = NativeWindow::new(true, None, false);
    let ext = RvgNativeExtensions {
        set_native_hooks: Some(install),
        set_fullscreen: Some(fullscreen),
        ..Default::default()
    };
    let opts = NativeArm64GpuOptions {
        loads_snapshot: true,
        ..Default::default()
    };
    let m = with_options(Arc::default(), Some(window.clone()), ext, opts).unwrap();
    assert!(!BOUND.get());
    assert_eq!(CALLS.get(), 1);
    let bytes = m.save_vmstate(&m.initial_cpu_state()).unwrap();
    m.restore_vmstate(&bytes).unwrap();
    assert!(BOUND.get());
    // The platform handle may not yet be available. Binding itself is sufficient.
    window.after_restore().unwrap();
    window.after_restore().unwrap();
    assert_eq!(CALLS.get(), 2);
    drop(m);
    assert_eq!(
        ORDER.take(),
        ["install", "load", "fullscreen", "remove", "release"]
    );
}

#[test]
fn rollback_unregisters_once_before_release_for_both_controls() {
    extern "C" fn fail_full(_: Handle, _: u32, _: u8) -> i32 {
        ORDER.with_borrow_mut(|v| v.push("fail"));
        -2
    }
    extern "C" fn fail_key(_: Handle, _: *const c_char) -> i32 {
        ORDER.with_borrow_mut(|v| v.push("fail"));
        -1
    }
    for full in [true, false] {
        let key = (!full).then(|| ExitHotkeySpec::parse("Ctrl+F12").unwrap());
        let w = NativeWindow::new(full, key, false);
        let ext = RvgNativeExtensions {
            set_native_hooks: Some(install),
            set_fullscreen: Some(fail_full),
            set_exit_hotkey: Some(fail_key),
            ..Default::default()
        };
        let t = Arc::new(fixture::Trace::default());
        assert!(machine(t.clone(), Some(w.clone()), ext, 0).is_err());
        assert!(t.released.load(SeqCst));
        assert_eq!(ORDER.take(), ["install", "fail", "remove", "release"]);
        assert!(!w.shutdown_requested());
    }
}

#[test]
fn registered_callbacks_expire_before_release_and_stay_inert() {
    let w = NativeWindow::new(
        true,
        Some(ExitHotkeySpec::parse("Ctrl+F12").unwrap()),
        false,
    );
    let ext = RvgNativeExtensions {
        set_native_hooks: Some(install),
        set_fullscreen: Some(fullscreen),
        set_exit_hotkey: Some(hotkey),
        ..Default::default()
    };
    let m = machine(Arc::default(), Some(w.clone()), ext, 0).unwrap();
    let hooks = HOOKS.take().unwrap();
    let cb = CALLBACKS.get().unwrap();
    drop(m);
    assert!(!w.shutdown_requested());
    // SAFETY: Retain only copied static callbacks and their expired opaque cookies.
    unsafe {
        hooks.exit_hotkey.unwrap()(hooks.ctx, 0);
        cb.close.unwrap()(cb.ctx);
    }
    assert!(!w.shutdown_requested());
}

#[test]
fn guest_and_host_resets_and_window_recreation_rearm_first_frame() {
    use fyrun_machine_arm64::platform::{ECAM_BASE, PCI_MMIO_BASE};
    let w = NativeWindow::new(true, None, true);
    let ext = RvgNativeExtensions {
        set_native_hooks: Some(install),
        set_fullscreen: Some(fullscreen),
        ..Default::default()
    };
    let mut m = machine(Arc::default(), Some(w.clone()), ext, 0).unwrap();
    let gpu = fyrun_devices::PciSlot::ReimsGraphics as u64;
    let ecam = ECAM_BASE | (gpu << 15);
    let host = Arc::get_mut(&mut m).unwrap();
    for (offset, value) in [
        (0x10, PCI_MMIO_BASE),
        (0x18, 0x8000_0000),
        (0x20, PCI_MMIO_BASE + 0x400000),
        (4, 6),
    ] {
        host.write_u32(ecam + offset, value as u32).unwrap();
    }
    host.write_u32(PCI_MMIO_BASE + 0x10, 0).unwrap();
    let ctrl = w.control(Arc::new(Arm64ControlHandler::new(m.clone())));
    let snapshot = || {
        let (s, generation) = ctrl.display_window_snapshot().unwrap();
        (s.window_created, s.fullscreen, s.hwnd, generation)
    };
    assert_eq!(snapshot(), (true, true, Some(42), Some(2)));
    let hooks = HOOKS.take().unwrap();
    let frame = hooks.first_frame.unwrap();
    // SAFETY: The cookie and functions are live for this device.
    unsafe { frame(hooks.ctx, 0, 1280, 800) };
    HOOKS.set(Some(hooks));
    m.devices().gpu.transport().reset().unwrap();
    assert_eq!(snapshot(), (true, true, Some(42), Some(3)));
    let hooks = HOOKS.take().unwrap();
    // SAFETY: Same live device, new borrowed handle token and dimensions.
    unsafe {
        hooks.window_created.unwrap()(hooks.ctx, 0, 1, std::ptr::without_provenance_mut(43));
        frame(hooks.ctx, 0, 800, 600);
    }
    assert_eq!(ctrl.display_window_gen(), Some(4));
    assert_eq!(snapshot(), (true, false, Some(43), Some(4)));
    let mut frames = Vec::new();
    let mut states = Vec::new();
    for event in ctrl.events_since(0).0 {
        match event {
            ControlEvent::DisplayFirstFrameGen { window_gen, event } => {
                frames.push((window_gen, event.width, event.height))
            }
            ControlEvent::DisplayWindowState(s) => states.push(s.window_gen),
            _ => {}
        }
    }
    assert_eq!(states, [1, 1, 2, 3, 4]);
    assert_eq!(
        frames,
        [
            (1, 1920, 1080),
            (2, 1280, 800),
            (3, 1024, 768),
            (4, 800, 600)
        ]
    );
}
