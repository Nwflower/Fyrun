//! Graphics subset of reims-vgpu-c/include/reims_vgpu.h (1ca308b2).
use crate::{Result, device};
use fyrun_host::HostLibrary;
use std::ffi::{c_char, c_void};

pub type Status = u32;
pub const RVG_OK: Status = 0;
pub const RVG_ERR_INVALID_ARGUMENT: Status = 1;
pub const RVG_ERR_METAL: Status = 3;
pub const RVG_ERR_GPU: Status = 4;
pub const RVG_ERR_HOST_RESOURCES: Status = 5;
pub const RVG_WHY_LENGTH: usize = 1024;
pub const RVG_GUEST_ARCH_X86_64: u32 = 0;
pub const RVG_GUEST_ARCH_ARM64: u32 = 1;
pub type Handle = *mut c_void;
#[cfg(windows)]
pub type Bell = Handle;
#[cfg(not(windows))]
pub type Bell = i32;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RvgDisplayCoord {
    pub x: u16,
    pub y: u16,
}
#[repr(C)]
pub struct RvgCursorGlyph {
    pub struct_size: u32,
    pub width: u32,
    pub height: u32,
    pub hot_spot: RvgDisplayCoord,
    pub rgba: *const u8,
    pub rgba_length: usize,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct RvgGraphicsCallbacks {
    pub struct_size: u32,
    pub ctx: Handle,
    pub raise_interrupt: Option<unsafe extern "C" fn(Handle, u32)>,
    pub cursor_glyph: Option<unsafe extern "C" fn(Handle, u32, *const RvgCursorGlyph)>,
    pub cursor_show: Option<unsafe extern "C" fn(Handle, u32, u8)>,
    pub cursor_move: Option<unsafe extern "C" fn(Handle, u32)>,
    pub route_doorbell: Option<unsafe extern "C" fn(Handle, u64, u32, u32, Bell) -> bool>,
    pub pool_add: Option<unsafe extern "C" fn(Handle, u64, Handle, u64)>,
    pub pool_remove: Option<unsafe extern "C" fn(Handle, u64, u64)>,
    pub scanout_written: Option<unsafe extern "C" fn(Handle, u32, u32, u64, u64) -> bool>,
}

#[repr(C)]
pub struct RvgMemoryRange {
    pub physical_address: u64,
    pub physical_length: u64,
    pub host_address: Handle,
}
#[repr(C)]
pub struct RvgMemoryMap {
    pub ranges: *const RvgMemoryRange,
    pub range_count: usize,
}

#[repr(C)]
pub struct RvgWindowScroll {
    pub struct_size: u32,
    pub dy: i32,
    pub dx: i32,
    pub phase: u32,
    pub momentum: u32,
    pub notches_dy: i32,
    pub notches_dx: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RvgWindowCallbacks {
    pub struct_size: u32,
    pub ctx: Handle,
    pub pointer: Option<unsafe extern "C" fn(Handle, u16, u16, u16, u16, u32)>,
    pub key: Option<unsafe extern "C" fn(Handle, u16, bool)>,
    pub close: Option<unsafe extern "C" fn(Handle)>,
    pub scroll: Option<unsafe extern "C" fn(Handle, *const RvgWindowScroll)>,
    pub resume: Option<unsafe extern "C" fn(Handle)>,
}

#[repr(C)]
pub struct RvgWindowConfig {
    pub struct_size: u32,
    pub callbacks: *const RvgWindowCallbacks,
    pub mode_width: u16,
    pub mode_height: u16,
    pub ratio_width: u16,
    pub ratio_height: u16,
}

#[repr(C)]
pub struct DeviceConfig<W, M> {
    pub struct_size: u32,
    pub callbacks: *const RvgGraphicsCallbacks,
    pub window: *const W,
    // Imported ranges must stay resident until process exit.
    pub memory_map: *const M,
    pub memory_files: *const c_void,
    pub guest_arch: u32,
    pub display_count: u32,
    pub display_windows: *const *const W,
    pub pool_physical_address: u64,
    pub pool_physical_length: u64,
    pub pool_host_memory: u32,
    pub headless_mode_width: u16,
    pub headless_mode_height: u16,
    pub headless_modes: *const RvgDisplayCoord,
    pub connected_displays: u32,
    pub loads_snapshot: u32,
}

pub type RvgGraphicsDeviceConfig = DeviceConfig<RvgWindowConfig, RvgMemoryMap>;
pub type RvgVtable = GraphicsApi<RvgGraphicsDeviceConfig>;

/// Q35 originally exposed opaque window/map pointers. Keep that Rust signature
/// (including the create export) while sharing the exact same C layout.
pub mod x86 {
    pub use super::*;
    use std::ffi::c_void;
    pub type RvgGraphicsDeviceConfig = DeviceConfig<c_void, c_void>;
    pub type RvgVtable = GraphicsApi<RvgGraphicsDeviceConfig>;
}

pub type SnapshotWrite = unsafe extern "C" fn(Handle, *const u8, usize) -> bool;
pub type SnapshotRead = unsafe extern "C" fn(Handle, *mut u8, usize) -> bool;
type Span = unsafe extern "C" fn(*const c_void, *mut u64) -> Handle;
type Ack = unsafe extern "C" fn(Handle, u64) -> Status;
type WriteWord = unsafe extern "C" fn(Handle, u64, u32);

// Fail compilation if a target's C layout differs from the pinned x64 header.
const _: () = {
    assert!(size_of::<RvgWindowConfig>() == 24);
    assert!(size_of::<RvgWindowCallbacks>() == 56);
    assert!(std::mem::offset_of!(RvgWindowCallbacks, close) == 32);
    assert!(std::mem::offset_of!(RvgWindowConfig, mode_width) == 16);
    assert!(std::mem::offset_of!(RvgGraphicsDeviceConfig, window) == 16);
    assert!(size_of::<RvgGraphicsDeviceConfig>() == 96);
    assert!(size_of::<x86::RvgGraphicsDeviceConfig>() == 96);
    assert!(size_of::<RvgGraphicsCallbacks>() == 80);
    assert!(size_of::<RvgMemoryMap>() == 16);
    assert!(size_of::<RvgMemoryRange>() == 24);
    assert!(std::mem::offset_of!(RvgGraphicsDeviceConfig, guest_arch) == 40);
    assert!(std::mem::offset_of!(RvgGraphicsDeviceConfig, connected_displays) == 88);
};

macro_rules! graphics_api {
    ($($name:ident: $signature:ty),+ $(,)?) => {
        pub struct GraphicsApi<C> {
            $(pub $name: $signature,)+
        }
        // Only function pointers are copied, never the configuration they borrow.
        impl<C> Copy for GraphicsApi<C> {}
        impl<C> Clone for GraphicsApi<C> {
            fn clone(&self) -> Self { *self }
        }
        impl<C> GraphicsApi<C> {
            /// # Safety
            /// Every present export must match the pinned C ABI. Keep its
            /// module loaded while using any function pointer or derived handle.
            pub unsafe fn load(library: &HostLibrary) -> Result<Self> {
                // SAFETY: The caller guarantees signatures and module lifetime.
                unsafe {
                    Ok(Self {
                        $($name: library.symbol(concat!(
                            "rvg_graphics_device_", stringify!($name)
                        )).map_err(device)?,)+
                    })
                }
            }
        }
    };
}

graphics_api! {
    create: unsafe extern "C" fn(*const C, *mut Handle) -> Status,
    release: unsafe extern "C" fn(Handle),
    reset: unsafe extern "C" fn(Handle),
    region: Span,
    scanouts: Span,
    scanouts_open: unsafe extern "C" fn(*const c_void) -> u32,
    mmio_read: unsafe extern "C" fn(Handle, u64) -> u32,
    mmio_write_taking: WriteWord,
    doorbell_write: WriteWord,
    set_doorbell: unsafe extern "C" fn(Handle, Bell) -> Status,
    pool_range: unsafe extern "C" fn(*const c_void, *mut u64) -> u64,
    pool_added: Ack,
    pool_removed: Ack,
    snapshot_check: unsafe extern "C" fn(*const c_void, *mut c_char, usize) -> Status,
    quiesce: unsafe extern "C" fn(Handle, *mut c_char, usize) -> Status,
    unquiesce: unsafe extern "C" fn(Handle) -> Status,
    snapshot_save: unsafe extern "C" fn(Handle, SnapshotWrite, Handle, *mut c_char, usize) -> Status,
    snapshot_load: unsafe extern "C" fn(Handle, SnapshotRead, Handle, *mut c_char, usize) -> Status,
}

#[repr(C)]
pub struct RvgMemoryRangeFile {
    #[cfg(windows)]
    pub handle: Handle,
    #[cfg(not(windows))]
    pub fd: i32,
    pub flags: u32,
    pub offset: u64,
}

const _: () = {
    assert!(size_of::<RvgMemoryRangeFile>() == if cfg!(windows) { 24 } else { 16 });
};

pub type FrameAt = unsafe extern "C" fn(
    Handle,
    u32,
    *mut u64,
    *mut Handle,
    *mut *mut u8,
    *mut u32,
    *mut u32,
) -> Status;
pub type Release = unsafe extern "C" fn(Handle);
pub type QuiesceForExit = unsafe extern "C" fn(u64) -> bool;

#[derive(Default, Copy, Clone)]
pub struct RvgExtensions {
    pub quiesce_for_exit: Option<QuiesceForExit>,
    pub display_frame_at: Option<FrameAt>,
    pub display_frame_release: Option<Release>,
    pub set_display_connected: Option<unsafe extern "C" fn(Handle, u32, u32) -> Status>,
    pub resumed: Option<unsafe extern "C" fn(Handle)>,
}
impl RvgExtensions {
    /// # Safety
    /// All present exports must match reims_vgpu.h and stay loaded throughout use.
    pub unsafe fn load(lib: &HostLibrary) -> Self {
        // SAFETY: Each optional name and inferred function type matches the pinned header.
        unsafe {
            Self {
                quiesce_for_exit: lib.symbol("rvg_quiesce_for_exit").ok(),
                display_frame_at: lib.symbol("rvg_graphics_device_display_frame_at").ok(),
                display_frame_release: lib.symbol("rvg_display_frame_release").ok(),
                set_display_connected: lib.symbol("rvg_graphics_device_set_display_connected").ok(),
                resumed: lib.symbol("rvg_graphics_device_resumed").ok(),
            }
        }
    }
}

pub const RVG_ABI_CAP_WIN32_ROUTE_DOORBELL_HANDLE: u64 = 1 << 0;
pub const RVG_ABI_CAP_VRAM_BUDGET: u64 = 1 << 1;
pub const RVG_ABI_CAP_PERSISTENT_SUSPEND_CAPS: u64 = 1 << 2;
pub const RVG_ABI_CAP_NATIVE_WINDOW_HOOKS: u64 = 1 << 3;

#[repr(C)]
#[derive(Default)]
pub struct RvgPersistentSuspendCaps {
    pub struct_size: u32,
    pub persistent_suspend_supported: u8,
    pub _pad: [u8; 3],
    pub persistent_suspend_reason: *const c_char,
}

#[repr(C)]
#[derive(Default)]
pub struct RvgVramBudget {
    pub struct_size: u32,
    pub supported: u8,
    pub _pad: [u8; 3],
    pub device_local_budget_bytes: u64,
    pub device_local_usage_bytes: u64,
}

#[repr(C)]
pub struct RvgNativeWindowHooks {
    pub struct_size: u32,
    pub ctx: Handle,
    pub window_created: Option<unsafe extern "C" fn(Handle, u32, u32, Handle)>,
    pub fullscreen_changed: Option<unsafe extern "C" fn(Handle, u32, u8)>,
    pub first_frame: Option<unsafe extern "C" fn(Handle, u32, u32, u32)>,
    pub exit_hotkey: Option<unsafe extern "C" fn(Handle, u32)>,
}

const _: () = {
    assert!(size_of::<RvgPersistentSuspendCaps>() == 16);
    assert!(size_of::<RvgVramBudget>() == 24);
    assert!(size_of::<RvgNativeWindowHooks>() == 48);
    assert!(std::mem::offset_of!(RvgGraphicsCallbacks, route_doorbell) == 48);
};

/// Standalone exports, independent of the required graphics vtable.
#[derive(Default, Clone, Copy)]
pub struct RvgNativeExtensions {
    pub abi_caps: Option<unsafe extern "C" fn() -> u64>,
    pub persistent_suspend_caps:
        Option<unsafe extern "C" fn(*const c_void, *mut RvgPersistentSuspendCaps) -> Status>,
    pub vram_budget: Option<unsafe extern "C" fn(*const c_void, *mut RvgVramBudget) -> Status>,
    pub set_fullscreen: Option<unsafe extern "C" fn(Handle, u32, u8) -> i32>,
    pub set_exit_hotkey: Option<unsafe extern "C" fn(Handle, *const c_char) -> i32>,
    pub window_handle: Option<unsafe extern "C" fn(*const c_void, u32, *mut u32) -> Handle>,
    pub set_native_hooks:
        Option<unsafe extern "C" fn(Handle, *const RvgNativeWindowHooks) -> Status>,
}

impl RvgNativeExtensions {
    /// # Safety
    /// Present symbols must implement native-caps v1 and remain loaded for all calls.
    pub unsafe fn load(lib: &HostLibrary) -> Self {
        // SAFETY: Caller guarantees each signature. Missing symbols select legacy behavior.
        unsafe {
            Self {
                abi_caps: lib.symbol("rvg_graphics_abi_caps").ok(),
                persistent_suspend_caps: lib
                    .symbol("rvg_graphics_device_persistent_suspend_caps")
                    .ok(),
                vram_budget: lib.symbol("rvg_graphics_device_vram_budget").ok(),
                set_fullscreen: lib.symbol("rvg_graphics_device_set_fullscreen").ok(),
                set_exit_hotkey: lib.symbol("rvg_graphics_device_set_exit_hotkey").ok(),
                window_handle: lib.symbol("rvg_graphics_device_window_handle").ok(),
                set_native_hooks: lib.symbol("rvg_graphics_device_set_native_hooks").ok(),
            }
        }
    }

    /// # Safety
    /// The device belongs to these live exports. Any returned reason is a
    /// device-lifetime, immutable NUL-terminated string per native-caps v1.
    pub(super) unsafe fn suspend(&self, h: Handle) -> fyrun_gpu_reims::PersistentSuspendCaps {
        use fyrun_gpu_reims::PersistentSuspendCaps;
        let unavailable = |reason: String| PersistentSuspendCaps {
            supported: false,
            reason: Some(reason),
        };
        let Some(probe) = self.persistent_suspend_caps else {
            return unavailable("legacy reims_vgpu DLL lacks suspend capability probe".into());
        };
        let struct_size = size_of::<RvgPersistentSuspendCaps>() as u32;
        let mut out = RvgPersistentSuspendCaps {
            struct_size,
            ..Default::default()
        };
        // SAFETY: Live device, exact-size writable output for this call.
        let code = unsafe { probe(h, &mut out) };
        if code != RVG_OK {
            return unavailable(format!("suspend capability probe failed ({code})"));
        }
        if out.struct_size != struct_size || out.persistent_suspend_supported > 1 {
            return unavailable("invalid suspend capability reply".into());
        }
        let reason = if out.persistent_suspend_reason.is_null() {
            None
        } else {
            // SAFETY: The device still owns the returned C string. Copy before returning.
            let text = unsafe { std::ffi::CStr::from_ptr(out.persistent_suspend_reason) };
            Some(text.to_string_lossy().into_owned())
        };
        PersistentSuspendCaps {
            supported: out.persistent_suspend_supported == 1,
            reason,
        }
    }
}

/// Probes persistent GPU suspend support using a temporary headless device.
///
/// # Safety
/// `library` must implement the pinned `reims_vgpu.h` ABI and native-caps v1 for present exports.
pub unsafe fn probe_persistent_suspend(
    library: std::sync::Arc<HostLibrary>,
) -> Result<fyrun_gpu_reims::PersistentSuspendCaps> {
    use fyrun_gpu_reims::PersistentSuspendCaps;
    unsafe extern "C" fn noop_raise(_: Handle, _: u32) {}
    // SAFETY: Caller guarantees native-caps v1 for any present export.
    let native = unsafe { RvgNativeExtensions::load(&library) };
    if native.persistent_suspend_caps.is_none() {
        return Ok(PersistentSuspendCaps {
            supported: false,
            reason: Some("legacy reims_vgpu DLL lacks suspend capability probe".into()),
        });
    }
    // SAFETY: Caller guarantees the pinned graphics vtable ABI.
    let api = unsafe { x86::RvgVtable::load(&library) }?;
    // SAFETY: Keep the library pinned because native threads may outlive device release.
    unsafe { crate::dylib::pin_module(api, library) }?;
    let callbacks = RvgGraphicsCallbacks {
        struct_size: size_of::<RvgGraphicsCallbacks>() as u32,
        ctx: std::ptr::null_mut(),
        raise_interrupt: Some(noop_raise),
        cursor_glyph: None,
        cursor_show: None,
        cursor_move: None,
        route_doorbell: None,
        pool_add: None,
        pool_remove: None,
        scanout_written: None,
    };
    let config = x86::RvgGraphicsDeviceConfig {
        struct_size: size_of::<x86::RvgGraphicsDeviceConfig>() as u32,
        callbacks: &callbacks,
        window: std::ptr::null(),
        memory_map: std::ptr::null(),
        memory_files: std::ptr::null(),
        guest_arch: RVG_GUEST_ARCH_X86_64,
        display_count: 0,
        display_windows: std::ptr::null(),
        pool_physical_address: 0,
        pool_physical_length: 0,
        pool_host_memory: 0,
        headless_mode_width: 0,
        headless_mode_height: 0,
        headless_modes: std::ptr::null(),
        connected_displays: 0,
        loads_snapshot: 0,
    };
    let mut handle: Handle = std::ptr::null_mut();
    // SAFETY: `config` and `callbacks` live through the call; `handle` is writable.
    let code = unsafe { (api.create)(&config, &mut handle) };
    if code != RVG_OK || handle.is_null() {
        return Err(device(format!(
            "reims_vgpu headless probe device creation failed ({code})"
        )));
    }
    // SAFETY: `handle` is live and belongs to `api`/`native`.
    let caps = unsafe { native.suspend(handle) };
    // SAFETY: Release the temporary headless probe device once the string has been copied.
    unsafe { (api.release)(handle) };
    Ok(caps)
}
