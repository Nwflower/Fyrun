//! Shared reims-vgpu device ownership, descriptor checks and backend operations.
pub use crate::dylib_construct::Arm64Exports;
use crate::{
    Result,
    abi::*,
    callbacks::Registration,
    device,
    stream::{self, explain, status},
};
use fyrun_gpu_reims::{
    BAR2_REGION_SIZE, BAR5_SIZE, HostSpan, NativeWindowHandle, NativeWindowHandleKind,
    PersistentSuspendCaps, ReimsGpuBackend, ReimsGpuHost, VramBudget,
};
use fyrun_host::HostLibrary;
use fyrun_types::{Gpa, GuestArch, NotifierHandle, ReimsGpuConfig, SharedPoolSlice, VmmError};
use std::marker::PhantomData;
use std::{
    ffi::c_void,
    io::{Read, Write},
    ptr::{self, NonNull},
    sync::{Arc, Mutex},
};

#[derive(Clone, Copy, Default)]
pub struct NativeGpuOptions {
    pub connected_displays: u32,
    pub loads_snapshot: bool,
}

pub use NativeGpuOptions as NativeArm64GpuOptions;
pub type NativeArm64ReimsGpuBackend = Backend<RvgGraphicsDeviceConfig>;
pub type NativeReimsGpuBackend<I> = Backend<x86::RvgGraphicsDeviceConfig, I>;

/// The x86 machine owns the synchronous thread-local RAM import scope.
///
/// # Safety
/// Descriptors must stay readable through create. Pin their backing memory
/// for the process lifetime, even if creation fails. Publish only a weak
/// reference to the device and never mutate its handle or exports.
pub unsafe trait X86Imports: Sized {
    fn new(host: &Arc<dyn ReimsGpuHost>) -> Result<Self>;
    fn map(&self) -> Option<RvgMemoryMap>;
    fn files(&self) -> *const c_void;
    fn publish(self, device: &Arc<Device>) -> Result<()>;
}

pub type SetHooks = unsafe extern "C" fn(Handle, *const RvgNativeWindowHooks) -> Status;

/// ARM64 window registration owned from before create through hook removal.
pub trait Window: Send + Sync {
    fn callbacks(&self) -> RvgWindowCallbacks;
    fn reset(&self);
    /// # Safety
    /// The handle belongs to this backend and has matching live hook exports.
    unsafe fn install(
        &self,
        gpu: &Arc<NativeArm64ReimsGpuBackend>,
        h: Handle,
        set: Option<SetHooks>,
        restore: bool,
    ) -> Result<()>;
    /// # Safety
    /// Called by the final owner before releasing the matching device.
    unsafe fn unregister(&self, h: Handle, set: Option<SetHooks>);
}

/// Keep one loader reference per create export for late native threads.
///
/// # Safety
/// The supplied library must own the matching vtable and optional exports.
pub unsafe fn pin_module<C>(api: GraphicsApi<C>, library: Arc<HostLibrary>) -> Result<()> {
    static MODULES: Mutex<Vec<(usize, Arc<HostLibrary>)>> = Mutex::new(Vec::new());
    let mut modules = MODULES
        .lock()
        .map_err(|_| device("module registry poisoned"))?;
    let key = api.create as usize;
    if !modules.iter().any(|(k, _)| *k == key) {
        modules.push((key, library))
    }
    Ok(())
}

pub struct Device<C = x86::RvgGraphicsDeviceConfig> {
    pub(crate) window: Option<Box<dyn Window>>,
    pub(crate) native: RvgNativeExtensions,
    pub ext: RvgExtensions,
    pub pool: (Gpa, u64),
    api: GraphicsApi<C>,
    pub h: NonNull<c_void>,
    pub(crate) callbacks: Registration,
    _library: Option<Arc<HostLibrary>>,
}
// SAFETY: The native handle may be used and released from any thread.
unsafe impl<C> Send for Device<C> {}
// SAFETY: C serializes internal device state and permits concurrent MMIO.
unsafe impl<C> Sync for Device<C> {}
impl<C> Drop for Device<C> {
    fn drop(&mut self) {
        if let Some(window) = self.window.take() {
            // SAFETY: Final device owner. Also rolls back partially configured windows.
            unsafe { window.unregister(self.h.as_ptr(), self.native.set_native_hooks) }
        }
        // SAFETY: Last owner, exactly one release. Rust drops the callback
        // registration and loader reference only after this call returns.
        unsafe { (self.api.release)(self.h.as_ptr()) }
    }
}
pub struct Backend<C, I = ()> {
    // Imports exist only during create. Keep their type for the static constructors.
    imports: PhantomData<fn() -> I>,
    pub(crate) device: Arc<Device<C>>,
    region: HostSpan,
    scanouts: Option<HostSpan>,
}

fn span(p: Handle, len: u64, expected: u64) -> Result<HostSpan> {
    if len != expected
        || !p.addr().is_multiple_of(4096)
        || p.addr().checked_add(len as usize).is_none()
    {
        return Err(device("invalid native graphics span"));
    }
    Ok(HostSpan {
        ptr: NonNull::new(p.cast()).ok_or_else(|| device("NULL native graphics span"))?,
        len,
    })
}

/// The checked descriptors and loader stay together until native creation.
pub(crate) struct Binding<C> {
    pub api: GraphicsApi<C>,
    pub native: RvgNativeExtensions,
    pub library: Option<Arc<HostLibrary>>,
    pub ext: RvgExtensions,
    pub opts: NativeGpuOptions,
}

impl<C> Binding<C> {
    fn modes(&self, cfg: &ReimsGpuConfig, arm64: bool) -> Result<Vec<RvgDisplayCoord>> {
        cfg.validate()?;
        let mask = self.opts.connected_displays;
        let count = cfg.displays.len() as u32;
        if arm64 {
            if cfg.guest_arch != GuestArch::Arm64
                || mask != 0
                || (cfg.pool_size == 0) != (cfg.pool_base.0 == 0)
            {
                return Err(device("invalid architecture, native display mask or pool"));
            }
        } else if (cfg.pool_size == 0 && cfg.pool_base.0 != 0)
            || (mask != 0
                && (cfg.guest_arch != GuestArch::X86_64
                    || count < 2
                    || mask & 1 == 0
                    || mask >> count != 0))
        {
            return Err(device("invalid native display mask or pool"));
        }
        let mut modes = Vec::new();
        for mode in &cfg.displays {
            if !matches!(mode.refresh_hz, 0 | 60) {
                return Err(device("GPU mode requires 60 Hz"));
            }
            modes.push(RvgDisplayCoord {
                x: mode.width.try_into().map_err(device)?,
                y: mode.height.try_into().map_err(device)?,
            });
        }
        Ok(modes)
    }

    pub(crate) fn prepare(
        self,
        host: Arc<dyn ReimsGpuHost>,
        cfg: &ReimsGpuConfig,
        arm64: bool,
    ) -> Result<Prepared<C>> {
        let modes = self.modes(cfg, arm64)?;
        let callbacks = Registration::new(host, arm64)?;
        // SAFETY: The constructor guarantees the probe signature and pins the library.
        let caps = self.native.abi_caps.map_or(0, |probe| unsafe { probe() });
        let table = callbacks.table(cfg, caps);
        Ok(Prepared {
            binding: self,
            modes,
            callbacks,
            table,
            arm64,
        })
    }
}

pub(crate) struct Prepared<C> {
    pub binding: Binding<C>,
    pub modes: Vec<RvgDisplayCoord>,
    callbacks: Registration,
    pub table: RvgGraphicsCallbacks,
    arm64: bool,
}

impl<C> Prepared<C> {
    pub(crate) fn create<I>(
        self,
        cfg: &ReimsGpuConfig,
        map: Option<RvgMemoryMap>,
        files: *const c_void,
        window: Option<Box<dyn Window>>,
    ) -> Result<Backend<C, I>> {
        let Self {
            binding,
            modes,
            callbacks,
            table,
            arm64,
        } = self;
        let Binding {
            api,
            native,
            library,
            ext,
            opts,
        } = binding;
        let mask = opts.connected_displays;
        let window_callbacks = window.as_ref().map(|w| w.callbacks());
        let window_config = window_callbacks.as_ref().map(|cb| RvgWindowConfig {
            struct_size: size_of::<RvgWindowConfig>() as u32,
            callbacks: cb,
            mode_width: modes[0].x,
            mode_height: modes[0].y,
            ratio_width: 0,
            ratio_height: 0,
        });
        let config = RvgGraphicsDeviceConfig {
            struct_size: size_of::<RvgGraphicsDeviceConfig>() as u32,
            callbacks: &table,
            window: window_config.as_ref().map_or(ptr::null(), ptr::from_ref),
            memory_map: map.as_ref().map_or(ptr::null(), ptr::from_ref),
            memory_files: files,
            display_windows: ptr::null(),
            guest_arch: match cfg.guest_arch {
                GuestArch::X86_64 => RVG_GUEST_ARCH_X86_64,
                GuestArch::Arm64 => RVG_GUEST_ARCH_ARM64,
            },
            display_count: modes.len() as u32,
            pool_physical_address: cfg.pool_base.0,
            pool_physical_length: cfg.pool_size,
            pool_host_memory: 0,
            headless_mode_width: 0,
            headless_mode_height: 0,
            headless_modes: modes.as_ptr(),
            connected_displays: mask,
            loads_snapshot: opts.loads_snapshot.into(),
        };
        let mut h = ptr::null_mut();
        // SAFETY: Fully initialized exact-size inputs are borrowed for create.
        // The out slot is writable and the callback cookie survives release.
        // C is either the typed config or its layout-identical opaque x86 view.
        status(
            unsafe { (api.create)(ptr::from_ref(&config).cast(), &mut h) },
            &[],
        )?;
        let mut owned = Device {
            native,
            pool: (Gpa(0), 0),
            window,
            ext,
            api,
            h: NonNull::new(h).ok_or_else(|| device("GPU create returned NULL"))?,
            callbacks,
            _library: library,
        };
        let (mut size, mut extra, mut len) = (0, 0, 0);
        // SAFETY: owned guards the live device and each output has its own u64.
        let (region, scanouts, base) = unsafe {
            (
                (api.region)(h, &mut size),
                (api.scanouts)(h, &mut extra),
                (api.pool_range)(h, &mut len),
            )
        };
        let region = span(region, size, BAR2_REGION_SIZE)?;
        // SAFETY: The live device is owned here and this query never calls back.
        if arm64 && (!scanouts.is_null() || extra != 0 || unsafe { (api.scanouts_open)(h) } != 0) {
            return Err(device("ARM64 GPU unexpectedly exposes BAR5"));
        }
        let scanouts = if mask == 0 && scanouts.is_null() && extra == 0 {
            None
        } else if mask != 0 && scanouts.addr() == region.ptr.as_ptr().addr() + size as usize {
            Some(span(scanouts, extra, BAR5_SIZE)?)
        } else {
            return Err(device("GPU BAR5 topology mismatch"));
        };
        if (len == 0 && base != 0)
            || (len != 0
                && (base != cfg.pool_base.0
                    || len > cfg.pool_size
                    || !len.is_multiple_of(SharedPoolSlice::GPA_ALIGN)))
        {
            return Err(device("invalid native pool range"));
        }
        owned.callbacks.check()?;
        owned.pool = (Gpa(base), len);
        Ok(Backend {
            imports: PhantomData,
            device: Arc::new(owned),
            region,
            scanouts,
        })
    }
}
/// Owned RGBA8888 frame snapshot read back from a native `reims_vgpu` display.
pub struct NativeDisplayFrame {
    pub width: u32,
    pub height: u32,
    pub frame_count: u64,
    pub rgba: Vec<u8>,
}

impl<C, I> Backend<C, I> {
    pub(crate) fn h(&self) -> Handle {
        self.device.h.as_ptr()
    }

    /// Reads back the latest presented scanout for `display` as opaque RGBA8888.
    pub fn read_display_frame(&self, display: u32) -> Result<NativeDisplayFrame> {
        struct FrameGuard(Handle, Release);
        impl Drop for FrameGuard {
            fn drop(&mut self) {
                // SAFETY: Sole owned frame handle; NULL is permitted. Pixel reads ended before drop.
                unsafe { (self.1)(self.0) }
            }
        }
        let (Some(read), Some(release)) = (
            self.device.ext.display_frame_at,
            self.device.ext.display_frame_release,
        ) else {
            return Err(device("native display readback unavailable"));
        };
        let (mut count, mut width, mut height) = (0u64, 0u32, 0u32);
        let (mut handle, mut pixels) = (ptr::null_mut(), ptr::null_mut());
        // SAFETY: The device is live and pinned; out-pointers are distinct writable locals.
        let code = unsafe {
            read(
                self.h(),
                display,
                &mut count,
                &mut handle,
                &mut pixels,
                &mut width,
                &mut height,
            )
        };
        let _frame = FrameGuard(handle, release);
        status(code, &[])?;
        let len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            .filter(|&n| n > 0 && n <= isize::MAX as usize)
            .ok_or_else(|| device("invalid native frame dimensions"))?;
        if pixels.is_null() || handle.is_null() {
            return Err(device("empty native GPU frame"));
        }
        // SAFETY: A successful call owns width*height immutable BGRX/BGRA pixels until release.
        let mut rgba = unsafe { std::slice::from_raw_parts(pixels, len) }.to_vec();
        for pixel in rgba.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
            // Native scanout surfaces are opaque BGRX8888 (macOS Metal leaves byte 3 = 0).
            pixel[3] = 0xFF;
        }
        Ok(NativeDisplayFrame {
            width,
            height,
            frame_count: count,
            rgba,
        })
    }

    fn window_status(&self, code: i32) -> Result<()> {
        let code = Status::try_from(code)
            .map_err(|_| device(format!("reims_vgpu window control failed ({code})")))?;
        status(code, &[])?;
        self.device.callbacks.check()
    }
}

// SAFETY: Construction checks descriptors, the C contract maintains their
// storage to final release, and Registration owns accepted route duplicates.
unsafe impl<C, I> ReimsGpuBackend for Backend<C, I> {
    fn vram_budget(&self) -> VramBudget {
        let Some(probe) = self.device.native.vram_budget else {
            return VramBudget::default();
        };
        let struct_size = size_of::<RvgVramBudget>() as u32;
        let mut out = RvgVramBudget {
            struct_size,
            ..Default::default()
        };
        // SAFETY: The device remains live with a distinct writable v1 output.
        if unsafe { probe(self.h(), &mut out) } != RVG_OK
            || out.struct_size != struct_size
            || out.supported != 1
        {
            return VramBudget::default();
        }
        VramBudget {
            supported: true,
            device_local_budget_bytes: out.device_local_budget_bytes,
            device_local_usage_bytes: out.device_local_usage_bytes,
        }
    }
    fn persistent_suspend_caps(&self) -> PersistentSuspendCaps {
        // SAFETY: Device pins the matching exports and any returned reason.
        unsafe { self.device.native.suspend(self.h()) }
    }
    fn set_native_fullscreen(&self, display: u32, fullscreen: bool) -> Result<()> {
        let set = self
            .device
            .native
            .set_fullscreen
            .ok_or(VmmError::Unsupported("native fullscreen control"))?;
        self.device.callbacks.check()?;
        // SAFETY: Live device and scalar arguments only.
        let code = unsafe { set(self.h(), display, fullscreen.into()) };
        self.window_status(code)
    }
    fn set_exit_hotkey(&self, chord: &str) -> Result<()> {
        let set = self
            .device
            .native
            .set_exit_hotkey
            .ok_or(VmmError::Unsupported("native exit hotkey"))?;
        let chord = std::ffi::CString::new(chord)
            .map_err(|_| VmmError::InvalidConfig("NUL in native exit hotkey".into()))?;
        self.device.callbacks.check()?;
        // SAFETY: The live device borrows the terminated UTF-8 chord only during this call.
        let code = unsafe { set(self.h(), chord.as_ptr()) };
        self.window_status(code)
    }
    fn native_window_handle(&self, display: u32) -> Option<NativeWindowHandle> {
        let query = self.device.native.window_handle?;
        let mut kind = 0;
        // SAFETY: The live device writes one kind. Never dereference or close the result.
        let raw = NonNull::new(unsafe { query(self.h(), display, &mut kind) })?;
        let kind = match kind {
            1 => NativeWindowHandleKind::Win32Hwnd,
            2 => NativeWindowHandleKind::WaylandSurface,
            3 => NativeWindowHandleKind::X11Window,
            _ => return None,
        };
        Some(NativeWindowHandle {
            kind,
            raw: raw.as_ptr().addr() as u64,
        })
    }
    fn region(&self) -> HostSpan {
        self.region
    }
    fn scanouts(&self) -> Option<HostSpan> {
        self.scanouts
    }
    fn scanouts_open(&self) -> bool {
        // SAFETY: The handle is live and this query never calls back.
        unsafe { (self.device.api.scanouts_open)(self.h()) == 1 }
    }
    fn mmio_read(&self, offset: u64) -> u32 {
        // SAFETY: The borrowed backend owns the live device for the entire read.
        unsafe { (self.device.api.mmio_read)(self.h(), offset) }
    }
    fn mmio_write(&self, offset: u64, value: u32) {
        // RGFX_REG_STATUS = RGFX_STATUS_RESET rearms native first-frame delivery.
        if (offset, value) == (0x10, 0)
            && let Some(window) = &self.device.window
        {
            window.reset();
        }
        // SAFETY: Device and callbacks are live and no adapter lock is held.
        unsafe { (self.device.api.mmio_write_taking)(self.h(), offset, value) }
    }
    fn doorbell_write(&self, offset: u64, value: u32) {
        // SAFETY: Device and callbacks are live through this synchronous write.
        unsafe { (self.device.api.doorbell_write)(self.h(), offset, value) }
    }
    fn set_control_doorbell(&self, handle: NotifierHandle) -> Result<()> {
        let bell = match handle {
            #[cfg(windows)]
            NotifierHandle::WindowsEvent(h) if h != 0 && h != usize::MAX => h as Handle,
            #[cfg(target_os = "linux")]
            NotifierHandle::LinuxEventFd(fd) if fd >= 0 => fd,
            _ => return Err(device("wrong host control notifier")),
        };
        // SAFETY: C validates and duplicates the platform handle during this call.
        status(
            unsafe { (self.device.api.set_doorbell)(self.h(), bell) },
            &[],
        )
    }
    fn pool_range(&self) -> (Gpa, u64) {
        self.device.pool
    }
    fn pool_added(&self, gpa: Gpa) -> Result<()> {
        // SAFETY: Live handle. C checks the address against pending additions.
        status(
            unsafe { (self.device.api.pool_added)(self.h(), gpa.0) },
            &[],
        )
    }
    fn pool_removed(&self, gpa: Gpa) -> Result<()> {
        // SAFETY: Live handle. C checks the address against pending removals.
        status(
            unsafe { (self.device.api.pool_removed)(self.h(), gpa.0) },
            &[],
        )
    }
    fn reset(&self) -> Result<()> {
        if let Some(window) = &self.device.window {
            window.reset();
        }
        // SAFETY: No host route lock is held over synchronous reset callbacks.
        unsafe { (self.device.api.reset)(self.h()) }
        self.device.callbacks.check()
    }
    fn snapshot_check(&self) -> Result<()> {
        self.device.callbacks.check()?;
        // SAFETY: explain lends a writable buffer for this call on a live handle.
        explain(|p, n| unsafe { (self.device.api.snapshot_check)(self.h(), p, n) })?;
        self.device.callbacks.check()
    }
    fn quiesce(&self) -> Result<()> {
        self.device.callbacks.check()?;
        // Layer 3 records the stopped state only on success. Report a callback
        // fault raised during the transition at the next snapshot operation.
        // SAFETY: explain lends n writable bytes and callbacks remain registered.
        explain(|p, n| unsafe { (self.device.api.quiesce)(self.h(), p, n) })
    }
    fn unquiesce(&self) -> Result<()> {
        // Unwind must report the actual native transition even after a failed save.
        // SAFETY: Live device, no callback or borrowed data.
        status(unsafe { (self.device.api.unquiesce)(self.h()) }, &[])
    }
    fn snapshot_save(&self, w: &mut dyn Write) -> Result<()> {
        self.device.callbacks.check()?;
        stream::save(&self.device.api, self.h(), w)?;
        self.device.callbacks.check()
    }
    fn snapshot_load(&self, r: &mut dyn Read) -> Result<()> {
        self.device.callbacks.check()?;
        stream::load(&self.device.api, self.h(), r)?;
        // A successful load starts native workers. Stop them before reporting
        // any callback fault so rollback cannot race a running device.
        // SAFETY: The live device and writable reason buffer span this synchronous call.
        explain(|p, n| unsafe { (self.device.api.quiesce)(self.h(), p, n) })?;
        self.device.callbacks.check()
    }
}
