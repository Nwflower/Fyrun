//! Single worker WGL share group. All contexts share the persistent base.
use super::*;
use std::cell::RefCell;
use windows_sys::Win32::Foundation::{ERROR_CLASS_ALREADY_EXISTS, GetLastError, HWND};
use windows_sys::Win32::Graphics::Gdi::{GetDC, HDC, ReleaseDC};
use windows_sys::Win32::Graphics::OpenGL::{
    ChoosePixelFormat, HGLRC, PFD_DOUBLEBUFFER, PFD_DRAW_TO_WINDOW, PFD_MAIN_PLANE,
    PFD_SUPPORT_OPENGL, PFD_TYPE_RGBA, PIXELFORMATDESCRIPTOR, SetPixelFormat,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleHandleW, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CS_OWNDC, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE,
    PeekMessageW, RegisterClassW, WNDCLASSW, WS_POPUP,
};
pub(super) static CALLBACKS: RendererCallbacks = RendererCallbacks {
    version: 1,
    write_fence: cb_write_fence,
    create_gl_context: cb_create_gl_context,
    destroy_gl_context: cb_destroy_gl_context,
    make_current: cb_make_current,
    later_versions: [null(); 4],
};

dll_api! {
    struct WglApi("system") {
        create_context = c"wglCreateContext": fn(HDC) -> HGLRC;
        delete_context = c"wglDeleteContext": fn(HGLRC) -> i32;
        make_current = c"wglMakeCurrent": fn(HDC, HGLRC) -> i32;
        get_current = c"wglGetCurrentContext": fn() -> HGLRC;
        get_proc_address = c"wglGetProcAddress": fn(*const c_char) -> *const c_void;
    }
}

dll_api! {
    struct GlApi("system") {
        create_context_attribs = c"wglCreateContextAttribsARB":
            fn(HDC, HGLRC, *const c_int) -> HGLRC;
        get_error = c"glGetError": fn() -> u32;
        get_string = c"glGetString": fn(u32) -> *const c_char;
        flush = c"glFlush": fn();
        pixel_store_i = c"glPixelStorei": fn(u32, c_int);
        read_pixels = c"glReadPixels": fn(c_int, c_int, c_int, c_int, u32, u32, *mut c_void);
        gen_framebuffers = c"glGenFramebuffers": fn(c_int, *mut u32);
        bind_framebuffer = c"glBindFramebuffer": fn(u32, u32);
        framebuffer_texture_2d = c"glFramebufferTexture2D": fn(u32, u32, u32, u32, c_int);
        check_framebuffer_status = c"glCheckFramebufferStatus": fn(u32) -> u32;
        gen_buffers = c"glGenBuffers": fn(c_int, *mut u32);
        bind_buffer = c"glBindBuffer": fn(u32, u32);
        buffer_data = c"glBufferData": fn(u32, isize, *const c_void, u32);
        map_buffer_range = c"glMapBufferRange": fn(u32, isize, isize, u32) -> *mut c_void;
        unmap_buffer = c"glUnmapBuffer": fn(u32) -> u8;
        fence_sync = c"glFenceSync": fn(u32, u32) -> *mut c_void;
        client_wait_sync = c"glClientWaitSync": fn(*mut c_void, u32, u64) -> u32;
        wait_sync = c"glWaitSync": fn(*mut c_void, u32, u64);
        delete_sync = c"glDeleteSync": fn(*mut c_void);
    }
}

pub(super) const GL_VENDOR: u32 = 0x1F00;
pub(super) const GL_RENDERER: u32 = 0x1F01;
pub(super) const GL_VERSION: u32 = 0x1F02;
pub(super) const GL_TEXTURE_2D: u32 = 0x0DE1;
pub(super) const GL_RGBA: u32 = 0x1908;
pub(super) const GL_UNSIGNED_BYTE: u32 = 0x1401;
pub(super) const GL_PACK_ALIGNMENT: u32 = 0x0D05;
pub(super) const GL_READ_FRAMEBUFFER: u32 = 0x8CA8;
pub(super) const GL_COLOR_ATTACHMENT0: u32 = 0x8CE0;
pub(super) const GL_FRAMEBUFFER_COMPLETE: u32 = 0x8CD5;
pub(super) const GL_PIXEL_PACK_BUFFER: u32 = 0x88EB;
pub(super) const GL_STREAM_READ: u32 = 0x88E1;
pub(super) const GL_MAP_READ_BIT: u32 = 0x0001;
pub(super) const GL_SYNC_GPU_COMMANDS_COMPLETE: u32 = 0x9117;
pub(super) const GL_TIMEOUT_EXPIRED: u32 = 0x911B;
pub(super) const GL_TIMEOUT_IGNORED: u64 = u64::MAX;

const WGL_CONTEXT_MAJOR_VERSION: c_int = 0x2091;
const WGL_CONTEXT_MINOR_VERSION: c_int = 0x2092;
const WGL_CONTEXT_PROFILE_MASK: c_int = 0x9126;
const WGL_CONTEXT_CORE_PROFILE_BIT: c_int = 1;
const WGL_CONTEXT_COMPATIBILITY_PROFILE_BIT: c_int = 2;

/// Hidden window plus the base context every other context shares with.
pub(super) struct WglHost {
    hwnd: HWND,
    hdc: HDC,
    wgl: WglApi,
    pub(super) base: HGLRC,
    contexts: RefCell<Vec<HGLRC>>,
}

impl WglHost {
    pub(super) fn new() -> Result<(Self, GlApi), String> {
        // SAFETY: plain Win32/WGL calls on handles created here and owned by this thread.
        unsafe {
            // Not a link-time import: hosts without OpenGL must still run the 2D backend.
            static OPENGL: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
            let opengl32 = if let Some(&h) = OPENGL.get() {
                h as _
            } else {
                let h = LoadLibraryExW(
                    to_wide("opengl32.dll".as_ref()).as_ptr(),
                    null_mut(),
                    LOAD_LIBRARY_SEARCH_SYSTEM32,
                );
                if h.is_null() {
                    return Err("cannot load opengl32.dll".into());
                }
                OPENGL.get_or_init(|| h as usize);
                h
            };
            let wgl = WglApi::load(|name| module_symbol(opengl32, name))?;

            let class = to_wide("FyRunGlHost".as_ref());
            let instance = GetModuleHandleW(null());
            let wc = WNDCLASSW {
                style: CS_OWNDC,
                lpfnWndProc: Some(DefWindowProcW),
                hInstance: instance,
                lpszClassName: class.as_ptr(),
                ..std::mem::zeroed()
            };
            // Fails harmlessly when an earlier backend instance already registered the class.
            if RegisterClassW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                return Err(std::io::Error::last_os_error().to_string());
            }
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                class.as_ptr(),
                WS_POPUP,
                0,
                0,
                16,
                16,
                null_mut(),
                null_mut(),
                instance,
                null(),
            );
            if hwnd.is_null() {
                return Err(format!(
                    "cannot create GL window: Win32 error {}",
                    GetLastError()
                ));
            }
            // From here on `Drop` releases whatever has been created.
            let mut host = Self {
                hwnd,
                hdc: GetDC(hwnd),
                wgl,
                base: null_mut(),
                contexts: RefCell::new(Vec::new()),
            };
            if host.hdc.is_null() {
                return Err(std::io::Error::last_os_error().to_string());
            }
            let pfd = PIXELFORMATDESCRIPTOR {
                nSize: size_of::<PIXELFORMATDESCRIPTOR>() as u16,
                nVersion: 1,
                dwFlags: PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL | PFD_DOUBLEBUFFER,
                iPixelType: PFD_TYPE_RGBA,
                cColorBits: 32,
                cAlphaBits: 8,
                iLayerType: PFD_MAIN_PLANE as u8,
                ..std::mem::zeroed()
            };
            let format = ChoosePixelFormat(host.hdc, &pfd);
            if format == 0 || SetPixelFormat(host.hdc, format, &pfd) == 0 {
                return Err(format!(
                    "no OpenGL pixel format: Win32 error {}",
                    GetLastError()
                ));
            }
            host.base = (host.wgl.create_context)(host.hdc);
            if host.base.is_null() || !host.make_current(host.base) {
                return Err(format!(
                    "cannot create base GL context: Win32 error {}",
                    GetLastError()
                ));
            }
            let gl = GlApi::load(|name| {
                let p = (host.wgl.get_proc_address)(name.as_ptr());
                // Failure is reported as 0, 1, 2, 3 or -1; core 1.1 functions only exist as exports.
                match p as isize {
                    -1..=3 => module_symbol(opengl32, name),
                    _ => p,
                }
            })
            .map_err(|e| format!("host OpenGL driver is too old: {e}"))?;
            Ok((host, gl))
        }
    }

    pub(super) fn make_current(&self, ctx: HGLRC) -> bool {
        // SAFETY: `ctx` is a live context created for `self.hdc` on this thread.
        unsafe { (self.wgl.make_current)(self.hdc, ctx) != 0 }
    }

    pub(super) fn pump_messages(&self) {
        // SAFETY: the window belongs to this thread and `msg` is valid storage.
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                DispatchMessageW(&msg);
            }
        }
    }
}

impl Drop for WglHost {
    fn drop(&mut self) {
        // SAFETY: releases handles owned by `self`; null handles are skipped.
        unsafe {
            if (self.wgl.make_current)(null_mut(), null_mut()) == 0 {
                eprintln!("release WGL context: {}", std::io::Error::last_os_error());
            }
            for ctx in self.contexts.take().into_iter().chain([self.base]) {
                if !ctx.is_null() && (self.wgl.delete_context)(ctx) == 0 {
                    eprintln!("delete WGL context: {}", std::io::Error::last_os_error());
                }
            }
            if !self.hdc.is_null() && ReleaseDC(self.hwnd, self.hdc) == 0 {
                eprintln!("release WGL DC failed");
            }
            if DestroyWindow(self.hwnd) == 0 {
                eprintln!("destroy WGL window: {}", std::io::Error::last_os_error());
            }
        }
    }
}

/// State reached from virglrenderer callbacks through the cookie pointer.
pub(super) struct HostState {
    pub(super) host: WglHost,
    pub(super) gl: GlApi,
    pub(super) retired: RefCell<Vec<u32>>,
}

unsafe extern "C" fn cb_write_fence(cookie: *mut c_void, fence: u32) {
    callback((), || {
        // SAFETY: the cookie is the boxed `HostState`, which outlives the renderer.
        let state = unsafe { &*cookie.cast::<HostState>() };
        state.retired.borrow_mut().push(fence);
    });
}

unsafe extern "C" fn cb_create_gl_context(
    cookie: *mut c_void,
    _scanout: c_int,
    param: *mut GlCtxParam,
) -> GlContext {
    callback(null_mut(), || {
        // SAFETY: see `cb_write_fence`; `param` is valid for this call.
        let (state, param) = unsafe { (&*cookie.cast::<HostState>(), &*param) };
        let profile = if param.compat_ctx != 0 {
            WGL_CONTEXT_COMPATIBILITY_PROFILE_BIT
        } else {
            WGL_CONTEXT_CORE_PROFILE_BIT
        };
        let attribs = [
            WGL_CONTEXT_MAJOR_VERSION,
            param.major_ver,
            WGL_CONTEXT_MINOR_VERSION,
            param.minor_ver,
            WGL_CONTEXT_PROFILE_MASK,
            profile,
            0,
        ];
        // SAFETY: `base` is alive for the whole lifetime of `HostState`. Sharing with the *current*
        // context instead would break as soon as the guest destroys that one.
        let ctx = unsafe {
            (state.gl.create_context_attribs)(state.host.hdc, state.host.base, attribs.as_ptr())
        };
        if !ctx.is_null() {
            state.host.contexts.borrow_mut().push(ctx);
        }
        ctx
    })
}

unsafe extern "C" fn cb_destroy_gl_context(cookie: *mut c_void, ctx: GlContext) {
    callback((), || {
        // SAFETY: see `cb_write_fence`.
        let state = unsafe { &*cookie.cast::<HostState>() };
        let mut contexts = state.host.contexts.borrow_mut();
        let Some(pos) = contexts.iter().position(|&c| c == ctx) else {
            return;
        };
        // SAFETY: `ctx` was created by `cb_create_gl_context` and is deleted exactly once. A context
        // is always left current so that later GL calls never run without one.
        unsafe {
            if (state.host.wgl.get_current)() == ctx && !state.host.make_current(state.host.base) {
                log_warning(format_args!(
                    "restore WGL base context: {}",
                    std::io::Error::last_os_error()
                ));
                return;
            }
            if (state.host.wgl.delete_context)(ctx) == 0 {
                log_warning(format_args!(
                    "delete WGL guest context: {}",
                    std::io::Error::last_os_error()
                ));
            } else {
                contexts.swap_remove(pos);
            }
        }
    });
}

unsafe extern "C" fn cb_make_current(
    cookie: *mut c_void,
    _scanout: c_int,
    ctx: GlContext,
) -> c_int {
    const EINVAL: c_int = 22;
    callback(-EINVAL, || {
        // SAFETY: see `cb_write_fence`.
        let state = unsafe { &*cookie.cast::<HostState>() };
        let ctx = if ctx.is_null() { state.host.base } else { ctx };
        if state.host.make_current(ctx) {
            0
        } else {
            -EINVAL
        }
    })
}
