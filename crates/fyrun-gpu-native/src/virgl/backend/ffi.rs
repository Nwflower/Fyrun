//! Windows x64 virglrenderer ABI, resolved at runtime.
use super::*;
use std::io::Write;
use std::os::windows::ffi::OsStrExt;
use std::sync::OnceLock;
use windows_sys::Win32::{
    Foundation::{GetLastError, HMODULE},
    System::{
        Diagnostics::Debug::{SEM_FAILCRITICALERRORS, SetThreadErrorMode},
        LibraryLoader::{GetProcAddress, LOAD_WITH_ALTERED_SEARCH_PATH, LoadLibraryExW},
    },
};
pub(super) const VIRGL_DLL: &str = "libvirglrenderer-1.dll";
// virglrenderer C API (virglrenderer.h)

#[repr(C)]
pub(super) struct Iovec {
    pub(super) base: *mut c_void,
    pub(super) len: usize,
}

#[repr(C)]
pub(super) struct VirglBox {
    pub(super) x: u32,
    pub(super) y: u32,
    pub(super) z: u32,
    pub(super) w: u32,
    pub(super) h: u32,
    pub(super) d: u32,
}

#[repr(C)]
pub(super) struct ResourceCreateArgs {
    pub(super) handle: u32,
    pub(super) target: u32,
    pub(super) format: u32,
    pub(super) bind: u32,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) depth: u32,
    pub(super) array_size: u32,
    pub(super) last_level: u32,
    pub(super) nr_samples: u32,
    pub(super) flags: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct ResourceInfo {
    pub(super) handle: u32,
    pub(super) virgl_format: u32,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) depth: u32,
    pub(super) flags: u32,
    pub(super) tex_id: u32,
    pub(super) stride: u32,
    pub(super) drm_fourcc: c_int,
    pub(super) fd: c_int,
}

#[repr(C)]
pub(super) struct GlCtxParam {
    pub(super) version: c_int,
    pub(super) shared: u8,
    pub(super) major_ver: c_int,
    pub(super) minor_ver: c_int,
    pub(super) compat_ctx: c_int,
}

pub(super) type GlContext = *mut c_void;

/// `struct virgl_renderer_callbacks`, version 1 (later members stay null).
#[repr(C)]
pub(super) struct RendererCallbacks {
    pub(super) version: c_int,
    pub(super) write_fence: unsafe extern "C" fn(*mut c_void, u32),
    pub(super) create_gl_context:
        unsafe extern "C" fn(*mut c_void, c_int, *mut GlCtxParam) -> GlContext,
    pub(super) destroy_gl_context: unsafe extern "C" fn(*mut c_void, GlContext),
    pub(super) make_current: unsafe extern "C" fn(*mut c_void, c_int, GlContext) -> c_int,
    pub(super) later_versions: [*const c_void; 4],
}

// SAFETY: the table is immutable and only holds function pointers.
unsafe impl Sync for RendererCallbacks {}

macro_rules! dll_api {
    ($(#[$m:meta])* struct $name:ident ($abi:literal) {
        $($field:ident = $sym:literal: fn($($arg:ty),*) $(-> $ret:ty)?;)*
    }) => {
        $(#[$m])*
        pub(super) struct $name { $(pub(super) $field: unsafe extern $abi fn($($arg),*) $(-> $ret)?,)* }

        impl $name {
            /// Resolves every entry point through `lookup`.
            ///
            /// # Safety
            /// `lookup` must return addresses of functions with the declared signatures.
            pub(super) unsafe fn load(lookup: impl Fn(&CStr) -> *const c_void) -> Result<Self, String> {
                Ok(Self { $($field: {
                    let p = lookup($sym);
                    if p.is_null() {
                        return Err(format!("missing entry point {}", $sym.to_string_lossy()));
                    }
                    // SAFETY: non-null, and the caller vouches for the signature.
                    unsafe {
                        std::mem::transmute::<
                            *const c_void,
                            unsafe extern $abi fn($($arg),*) $(-> $ret)?,
                        >(p)
                    }
                },)* })
            }
        }
    };
}

dll_api! {
    struct VirglApi("C") {
        init = c"virgl_renderer_init": fn(*mut c_void, c_int, *const RendererCallbacks) -> c_int;
        cleanup = c"virgl_renderer_cleanup": fn(*mut c_void);
        reset = c"virgl_renderer_reset": fn();
        poll = c"virgl_renderer_poll": fn();
        force_ctx_0 = c"virgl_renderer_force_ctx_0": fn();
        get_cap_set = c"virgl_renderer_get_cap_set": fn(u32, *mut u32, *mut u32);
        fill_caps = c"virgl_renderer_fill_caps": fn(u32, u32, *mut c_void);
        context_create = c"virgl_renderer_context_create": fn(u32, u32, *const c_char) -> c_int;
        context_destroy = c"virgl_renderer_context_destroy": fn(u32);
        ctx_attach_resource = c"virgl_renderer_ctx_attach_resource": fn(c_int, c_int);
        ctx_detach_resource = c"virgl_renderer_ctx_detach_resource": fn(c_int, c_int);
        resource_create = c"virgl_renderer_resource_create":
            fn(*mut ResourceCreateArgs, *mut Iovec, u32) -> c_int;
        resource_unref = c"virgl_renderer_resource_unref": fn(u32);
        resource_attach_iov = c"virgl_renderer_resource_attach_iov":
            fn(c_int, *mut Iovec, c_int) -> c_int;
        resource_detach_iov = c"virgl_renderer_resource_detach_iov":
            fn(c_int, *mut *mut Iovec, *mut c_int);
        resource_get_info = c"virgl_renderer_resource_get_info":
            fn(c_int, *mut ResourceInfo) -> c_int;
        // Parameters: res, ctx, level, stride, layer_stride, box, offset, iov, iov_count
        transfer_read_iov = c"virgl_renderer_transfer_read_iov":
            fn(u32, u32, u32, u32, u32, *mut VirglBox, u64, *mut Iovec, c_int) -> c_int;
        transfer_write_iov = c"virgl_renderer_transfer_write_iov":
            fn(u32, u32, c_int, u32, u32, *mut VirglBox, u64, *mut Iovec, u32) -> c_int;
        submit_cmd = c"virgl_renderer_submit_cmd": fn(*mut c_void, c_int, c_int) -> c_int;
        create_fence = c"virgl_renderer_create_fence": fn(c_int, u32) -> c_int;
        set_log_callback = c"virgl_set_log_callback":
            fn(unsafe extern "C" fn(c_int, *const c_char, *mut c_void), *mut c_void, *const c_void);
    }
}

pub(super) fn to_wide(s: &std::ffi::OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// Pin one module for the process lifetime. RendererClaim serializes loading.
/// Only absolute executable and PATH directories participate in discovery.
pub(super) fn load_virgl_dll() -> Result<HMODULE, String> {
    static MODULE: OnceLock<usize> = OnceLock::new();
    if let Some(&handle) = MODULE.get() {
        return Ok(handle as HMODULE);
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut dll = None;
    for dir in exe
        .parent()
        .map(|p| p.to_owned())
        .into_iter()
        .chain(std::env::split_paths(&path))
    {
        if !dir.is_absolute() {
            continue;
        }
        let candidate = dir.join(VIRGL_DLL);
        if candidate
            .try_exists()
            .map_err(|e| format!("{}: {e}", candidate.display()))?
        {
            dll = Some(candidate);
            break;
        }
    }
    let dll = dll.ok_or_else(|| format!("cannot load {VIRGL_DLL}: file absent"))?;
    let wide = to_wide(dll.as_os_str());
    let mut old_mode = 0;
    // SAFETY: Absolute, NUL-terminated path. Restore this worker's error
    // mode before returning. Keep a single reference for all renderer instances.
    unsafe {
        if SetThreadErrorMode(SEM_FAILCRITICALERRORS, &mut old_mode) == 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let module = LoadLibraryExW(wide.as_ptr(), null_mut(), LOAD_WITH_ALTERED_SEARCH_PATH);
        let code = GetLastError();
        if !module.is_null() {
            MODULE.get_or_init(|| module as usize);
        }
        if SetThreadErrorMode(old_mode, null_mut()) == 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        if module.is_null() {
            return Err(format!(
                "{} present but failed to load: Win32 error {code}",
                dll.display()
            ));
        }
        Ok(module)
    }
}

pub(super) fn module_symbol(module: HMODULE, name: &CStr) -> *const c_void {
    // SAFETY: `module` is a loaded library that is never unloaded.
    unsafe { GetProcAddress(module, name.as_ptr().cast()) }
        .map_or(null(), |f| f as usize as *const c_void)
}

/// No unwind may escape through virglrenderer's C stack. Even the panic
/// payload can have a panicking destructor, so leave it untouched on failure.
pub(super) fn callback<T>(failure: T, f: impl FnOnce() -> T + std::panic::UnwindSafe) -> T {
    match std::panic::catch_unwind(f) {
        Ok(value) => value,
        Err(payload) => {
            std::mem::forget(payload);
            let _ = writeln!(std::io::stderr(), "[virgl] renderer callback panicked");
            failure
        }
    }
}

pub(super) fn log_warning(text: std::fmt::Arguments<'_>) {
    const MAX_MESSAGES: u32 = 200;
    static PRINTED: AtomicU32 = AtomicU32::new(0);
    // The guest controls how many errors it provokes, so the total is capped.
    let n = PRINTED.fetch_add(1, Ordering::Relaxed);
    if n < MAX_MESSAGES {
        let _ = writeln!(std::io::stderr(), "[virgl] {text}");
    } else if n == MAX_MESSAGES {
        let _ = writeln!(std::io::stderr(), "[virgl] further messages suppressed");
    }
}

pub(super) unsafe extern "C" fn cb_log(level: c_int, message: *const c_char, _user: *mut c_void) {
    callback((), || {
        const LEVEL_WARNING: c_int = 2;
        if level >= LEVEL_WARNING && !message.is_null() {
            // SAFETY: virglrenderer passes a NUL-terminated string valid for this call.
            let text = unsafe { CStr::from_ptr(message) }.to_string_lossy();
            log_warning(format_args!("{}", text.trim_end()));
        }
    });
}
