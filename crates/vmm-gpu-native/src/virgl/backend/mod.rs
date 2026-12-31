//! VirGL 3D backend for `virtio-gpu`: guest OpenGL command streams rendered on the host GPU by
//! `libvirglrenderer-1.dll`, loaded at runtime so the executable never links against it.
//!
//! Everything here runs on the GPU worker thread, which owns a hidden window and one *base* WGL
//! context that lives as long as the backend. virglrenderer asks for further contexts through
//! callbacks; they always join the base context's share group, never that of a context the guest
//! may already have destroyed. The base context is also used to read scanout textures back, so
//! virglrenderer's own GL state is left untouched.

use crate::device;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{CStr, c_char, c_int, c_void};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;
use vmm_contracts::{Gpa, GuestMemory, PinnedGuestSlice};
use vmm_devices::virtio::{gpu_proto::*, *};

#[macro_use]
mod ffi;
mod commands;
mod gl;
mod readback;
use ffi::*;
use gl::*;

/// Construct on the GPU worker that will own the renderer and its WGL contexts.
pub fn create(
    config: GpuDisplayConfig,
    frames: FramePublisher,
) -> Result<Box<dyn VirtioGpuBackend>, vmm_contracts::VmmError> {
    let soft = Soft2dBackend::new(config, frames.clone())?;
    Ok(Box::new(
        VirglBackend::new(soft, frames, config.scanouts).map_err(device)?,
    ))
}
struct Backing {
    _pins: Vec<PinnedGuestSlice>,
    _iov: Box<[Iovec]>,
}
struct Resource {
    spec: Resource3d,
    backing: Option<Backing>,
}

#[derive(Clone, Copy)]
struct Scanout {
    index: u32,
    resource: u32,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

/// One asynchronous scanout readback into a pixel buffer object.
struct Readback {
    index: u32,
    pbo: u32,
    sync: *mut c_void,
    width: u32,
    height: u32,
    /// GL returned the bottom guest row first.
    bottom_up: bool,
}

/// Pixel buffers in rotation; when all are in flight, a flush waits for the oldest.
const READBACK_SLOTS: usize = 3;

/// virglrenderer keeps process-global state, so only one backend may exist at a time.
static RENDERER_IN_USE: AtomicBool = AtomicBool::new(false);

struct RendererClaim;

impl RendererClaim {
    fn take() -> Result<Self, String> {
        if RENDERER_IN_USE.swap(true, Ordering::AcqRel) {
            return Err("virglrenderer is already in use in this process".to_owned());
        }
        Ok(Self)
    }
}

impl Drop for RendererClaim {
    fn drop(&mut self) {
        RENDERER_IN_USE.store(false, Ordering::Release);
    }
}

struct VirglBackend {
    api: VirglApi,
    state: Box<HostState>,
    soft: Soft2dBackend,
    capsets: Vec<GpuCapsetInfo>,
    contexts: HashSet<u32>,
    resources: HashMap<u32, Resource>,
    fences: VecDeque<FenceToken>,
    scanouts: Vec<Option<Scanout>>,
    fbo: u32,
    free_pbos: Vec<u32>,
    readbacks: VecDeque<Readback>,
    display: FramePublisher,
    _claim: RendererClaim,
}
// SAFETY: Private renderer constructed inside the GPU factory. The worker
// invokes and drops it on that same thread. Handles never escape to callers.
unsafe impl Send for VirglBackend {}
impl VirglBackend {
    fn new(soft: Soft2dBackend, display: FramePublisher, scanouts: u32) -> Result<Self, String> {
        let claim = RendererClaim::take()?;
        let dll = load_virgl_dll()?;
        // SAFETY: signatures follow virglrenderer.h.
        let api = unsafe { VirglApi::load(|name| module_symbol(dll, name)) }
            .map_err(|e| format!("incompatible {VIRGL_DLL}: {e}"))?;
        let (host, gl) = WglHost::new()?;
        let state = Box::new(HostState {
            host,
            gl,
            retired: RefCell::new(Vec::new()),
        });
        let cookie = (&raw const *state).cast_mut().cast::<c_void>();
        // SAFETY: the base context is current on this thread, `CALLBACKS` is static, and `state`
        // lives until `virgl_renderer_cleanup` has run in `Drop`.
        let capsets = unsafe {
            (api.set_log_callback)(cb_log, null_mut(), null());
            let rc = (api.init)(cookie, 0, &CALLBACKS);
            if rc != 0 {
                return Err(format!("virgl_renderer_init failed ({rc})"));
            }
            [CAPSET_VIRGL, CAPSET_VIRGL2]
                .into_iter()
                .filter_map(|id| {
                    let (mut max_version, mut max_size) = (0, 0);
                    (api.get_cap_set)(id, &mut max_version, &mut max_size);
                    (max_size > 0).then_some(GpuCapsetInfo {
                        id,
                        max_version,
                        max_size,
                    })
                })
                .collect::<Vec<_>>()
        };

        let mut backend = Self {
            api,
            state,
            soft,
            display,
            capsets,
            contexts: HashSet::new(),
            resources: HashMap::new(),
            fences: VecDeque::new(),
            scanouts: vec![None; scanouts as usize],
            fbo: 0,
            free_pbos: vec![0; READBACK_SLOTS],
            readbacks: VecDeque::new(),
            _claim: claim,
        };
        if backend.capsets.is_empty() || backend.capsets.iter().any(|c| c.max_size > 1 << 20) {
            return Err("invalid VirGL capability sets".into());
        }
        if !backend.state.host.make_current(backend.state.host.base) {
            return Err("WGL base context lost".into());
        }
        // SAFETY: the base context is current; pointers reference valid storage.
        unsafe {
            let gl = &backend.state.gl;
            (gl.gen_framebuffers)(1, &mut backend.fbo);
            (gl.gen_buffers)(READBACK_SLOTS as c_int, backend.free_pbos.as_mut_ptr());
            if backend.fbo == 0 || backend.free_pbos.contains(&0) {
                return Err("failed to allocate GL readback objects".into());
            }
            (gl.pixel_store_i)(GL_PACK_ALIGNMENT, 4);
            let text = |name| {
                let p = (gl.get_string)(name);
                if p.is_null() {
                    "?".into()
                } else {
                    CStr::from_ptr(p).to_string_lossy()
                }
            };
            eprintln!(
                "[fyrun] virgl: host GPU {} / {} (OpenGL {})",
                text(GL_VENDOR),
                text(GL_RENDERER),
                text(GL_VERSION)
            );
        }
        backend.leave_base_context();
        Ok(backend)
    }

    /// Hands the thread's GL context back to virglrenderer after using the base context.
    fn leave_base_context(&self) {
        // SAFETY: the renderer is initialized and called on its own thread.
        unsafe { (self.api.force_ctx_0)() };
    }

    fn destroy_guest_state(&mut self) {
        self.scanouts.fill(None);
        self.discard_readbacks();
        for ctx in self.contexts.drain() {
            // SAFETY: Each live guest context is destroyed once before releasing resources.
            unsafe { (self.api.context_destroy)(ctx) };
        }
        for id in self.resources.keys().copied().collect::<Vec<_>>() {
            self.destroy_resource(id);
        }
    }
}
impl VirtioGpuBackend for VirglBackend {
    fn name(&self) -> &'static str {
        "virgl"
    }
    fn caps(&self) -> GpuBackendCaps {
        GpuBackendCaps {
            features: VIRGL,
            num_capsets: self.capsets.len() as u32,
        }
    }
    fn capset_info(&self, i: u32) -> GpuResult<GpuCapsetInfo> {
        self.capsets
            .get(i as usize)
            .copied()
            .ok_or(GpuBackendError::Guest(INVALID_PARAMETER))
    }
    fn capset(&self, id: u32, version: u32) -> GpuResult<Vec<u8>> {
        let c = self
            .capsets
            .iter()
            .find(|c| c.id == id && version <= c.max_version)
            .ok_or(GpuBackendError::Guest(INVALID_PARAMETER))?;
        let len = c.max_size as usize;
        let mut data = vec![0u64; len.div_ceil(8)];
        // SAFETY: The aligned allocation covers get_cap_set's byte count.
        // Copy only that many initialized bytes before the allocation drops.
        unsafe {
            (self.api.fill_caps)(id, version, data.as_mut_ptr().cast());
            Ok(std::slice::from_raw_parts(data.as_ptr().cast::<u8>(), len).to_vec())
        }
    }
    fn execute(
        &mut self,
        ctx: u32,
        cmd: GpuCommand<'_>,
        mem: &dyn GuestMemory,
    ) -> GpuResult<GpuResponse> {
        self.dispatch(ctx, cmd, mem)
    }
    fn create_fence(&mut self, fence: FenceToken) -> crate::Result<bool> {
        // SAFETY: Renderer context zero exists. C int preserves all token bits.
        if unsafe { (self.api.create_fence)(fence.token as c_int, 0) } != 0 {
            return Err(device("VirGL fence creation failed"));
        }
        self.fences.push_back(fence);
        Ok(false)
    }
    fn poll(&mut self, retired: &mut Vec<FenceToken>) -> crate::Result<()> {
        self.state.host.pump_messages();
        // SAFETY: Synchronous worker callbacks only, no borrow of retired across poll.
        unsafe { (self.api.poll)() };
        for token in self.state.retired.borrow_mut().drain(..) {
            if let Some(i) = self.fences.iter().position(|f| f.token == token) {
                retired.extend(self.fences.drain(..=i));
            }
        }
        self.finish_readbacks(false).map_err(device)
    }
    fn idle_poll(&self) -> Option<Duration> {
        Some(Duration::from_millis(if !self.readbacks.is_empty() {
            1
        } else if self.contexts.is_empty() {
            100
        } else {
            10
        }))
    }
    fn check_save_ready(&self) -> crate::Result<()> {
        super::migration_ready(
            !self.contexts.is_empty()
                || !self.resources.is_empty()
                || !self.fences.is_empty()
                || !self.readbacks.is_empty(),
        )
    }
    fn snapshot_2d(&self) -> crate::Result<Vec<u8>> {
        self.check_save_ready()?;
        self.soft.snapshot_2d()
    }
    fn restore_2d(&mut self, data: &[u8], mem: &dyn GuestMemory) -> crate::Result<()> {
        self.check_save_ready()?;
        self.soft.restore_2d(data, mem)
    }
    fn reset(&mut self) -> crate::Result<()> {
        self.destroy_guest_state();
        // SAFETY: flags=0 disables async callbacks. Reset synchronously discards
        // renderer fences on this worker before any transport token can be reused.
        unsafe { (self.api.reset)() };
        self.leave_base_context();
        self.state.retired.borrow_mut().clear();
        self.fences.clear();
        self.soft.reset()
    }
}
impl Drop for VirglBackend {
    fn drop(&mut self) {
        self.destroy_guest_state();
        // SAFETY: Cookie and GL host remain live until cleanup returns.
        unsafe { (self.api.cleanup)((&raw const *self.state).cast_mut().cast()) };
    }
}
