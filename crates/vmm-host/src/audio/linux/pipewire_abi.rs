//! Linux x86-64 PipeWire 0.3 stream and SPA interleaved buffer ABI.
use crate::dylib::HostLibrary;
use std::ffi::{CStr, c_char, c_void};
use std::sync::OnceLock;
use vmm_contracts::VmmError;

pub type Handle = *mut c_void;

#[repr(C)]
pub struct Events {
    pub version: u32,
    pub destroy: usize,
    pub state_changed: unsafe extern "C" fn(Handle, i32, i32, *const c_char),
    pub control_io: [usize; 2],
    pub param_changed: unsafe extern "C" fn(Handle, u32, *const u32),
    pub buffers: [usize; 2],
    pub process: unsafe extern "C" fn(Handle),
    pub reserved: [usize; 4],
}

#[repr(C)]
pub struct Buffer {
    pub spa: *mut SpaBuffer,
    user: Handle,
    pub size: u64,
    pub requested: u64,
}

#[repr(C)]
pub struct SpaBuffer {
    n_metas: u32,
    pub n_datas: u32,
    metas: Handle,
    pub datas: *mut Data,
}
#[repr(C)]
pub struct Data {
    kind: u32,
    flags: u32,
    fd: i64,
    map_offset: u32,
    pub maxsize: u32,
    pub data: *mut u8,
    pub chunk: *mut Chunk,
}
#[repr(C)]
pub struct Chunk {
    pub offset: u32,
    pub size: u32,
    pub stride: i32,
    pub flags: i32,
}

pub struct Api {
    pub new_loop: unsafe extern "C" fn(*const c_char, Handle) -> Handle,
    pub start: unsafe extern "C" fn(Handle) -> i32,
    pub stop: unsafe extern "C" fn(Handle),
    pub lock: unsafe extern "C" fn(Handle),
    pub unlock: unsafe extern "C" fn(Handle),
    pub destroy_loop: unsafe extern "C" fn(Handle),
    pub get_loop: unsafe extern "C" fn(Handle) -> Handle,
    pub properties: unsafe extern "C" fn(*const c_char, ...) -> Handle,
    pub new_stream:
        unsafe extern "C" fn(Handle, *const c_char, Handle, *const Events, Handle) -> Handle,
    pub connect: unsafe extern "C" fn(Handle, i32, u32, u32, *const *const c_void, u32) -> i32,
    pub disconnect: unsafe extern "C" fn(Handle) -> i32,
    pub destroy_stream: unsafe extern "C" fn(Handle),
    pub dequeue: unsafe extern "C" fn(Handle) -> *mut Buffer,
    pub queue: unsafe extern "C" fn(Handle, *mut Buffer) -> i32,
    _library: HostLibrary,
}

impl Api {
    pub fn get() -> Result<&'static Self, VmmError> {
        // pw_init is process-global. Pin the module so plugins and callbacks never
        // outlive it, including when two independent audio workers open concurrently.
        static API: OnceLock<Result<Api, String>> = OnceLock::new();
        API.get_or_init(|| Self::load().map_err(|e| e.to_string()))
            .as_ref()
            .map_err(|e| VmmError::Device(e.clone()))
    }

    fn load() -> Result<Self, VmmError> {
        let library = HostLibrary::open("libpipewire-0.3.so.0")?;
        // SAFETY: Signatures follow pipewire/{pipewire,thread-loop,stream}.h.
        // The version is a static C string. pw_init accepts two null arguments.
        unsafe {
            let version: unsafe extern "C" fn() -> *const c_char =
                library.symbol("pw_get_library_version")?;
            let raw = version();
            if raw.is_null() {
                return Err(VmmError::Device("unknown PipeWire version".into()));
            }
            let name = CStr::from_ptr(raw).to_string_lossy();
            let mut parts = name
                .split('.')
                .map(|part| part.parse::<u32>().unwrap_or_default());
            let (major, minor, patch) = (parts.next(), parts.next(), parts.next());
            if (major, minor, patch) < (Some(0), Some(3), Some(50)) {
                return Err(VmmError::Device(format!(
                    "PipeWire {name} lacks pw_buffer.requested"
                )));
            }
            let init: unsafe extern "C" fn(*mut i32, *mut *mut *mut c_char) =
                library.symbol("pw_init")?;
            let api = Self {
                new_loop: library.symbol("pw_thread_loop_new")?,
                start: library.symbol("pw_thread_loop_start")?,
                stop: library.symbol("pw_thread_loop_stop")?,
                lock: library.symbol("pw_thread_loop_lock")?,
                unlock: library.symbol("pw_thread_loop_unlock")?,
                destroy_loop: library.symbol("pw_thread_loop_destroy")?,
                get_loop: library.symbol("pw_thread_loop_get_loop")?,
                properties: library.symbol("pw_properties_new")?,
                new_stream: library.symbol("pw_stream_new_simple")?,
                connect: library.symbol("pw_stream_connect")?,
                disconnect: library.symbol("pw_stream_disconnect")?,
                destroy_stream: library.symbol("pw_stream_destroy")?,
                dequeue: library.symbol("pw_stream_dequeue_buffer")?,
                queue: library.symbol("pw_stream_queue_buffer")?,
                _library: library,
            };
            init(std::ptr::null_mut(), std::ptr::null_mut());
            Ok(api)
        }
    }
}
