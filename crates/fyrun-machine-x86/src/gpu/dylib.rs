//! Q35 factory with the active machine's scoped guest RAM imports.
use crate::{BackendFactory, gpu::binding::Imports, gpu_abi::RvgVtable};
pub(crate) use fyrun_gpu_native::dylib::Device;
pub use fyrun_gpu_native::dylib::NativeGpuOptions;
use fyrun_host::HostLibrary;
use fyrun_types::ReimsGpuConfig;
use std::sync::Arc;
pub type NativeReimsGpuBackend = fyrun_gpu_native::dylib::NativeReimsGpuBackend<Imports>;

/// # Safety
/// The library must implement the pinned reims_vgpu.h ABI, including allocation,
/// callback and threading guarantees, and native-caps v1 for matching exports.
/// Use the same config as Machine::attach_gpu.
pub unsafe fn native_gpu_factory(
    library: Arc<HostLibrary>,
    cfg: ReimsGpuConfig,
    opts: NativeGpuOptions,
) -> BackendFactory {
    Box::new(move |host| {
        // SAFETY: Caller guarantees the pinned ABI. Retain one loader reference
        // per module for the process because native threads may outlive release.
        let api = unsafe { RvgVtable::load(&library) }?;
        // SAFETY: The create export was resolved from this library above.
        unsafe { fyrun_gpu_native::dylib::pin_module(api, library.clone()) }?;
        // SAFETY: The pinned library satisfies the vtable contract even after release.
        Ok(Arc::new(unsafe {
            NativeReimsGpuBackend::from_vtable(api, Some(library), host, &cfg, opts)
        }?))
    })
}
