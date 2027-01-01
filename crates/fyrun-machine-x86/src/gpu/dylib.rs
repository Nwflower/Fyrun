//! Q35 factory with the active machine's scoped guest RAM imports.
use crate::{
    BackendFactory,
    gpu::{
        binding::Imports,
        window::{X86NativeWindow, X86WindowRegistration},
    },
    gpu_abi::RvgVtable,
};
pub(crate) use fyrun_gpu_native::dylib::Device;
pub use fyrun_gpu_native::dylib::NativeGpuOptions;
use fyrun_gpu_native::dylib::Window;
use fyrun_host::HostLibrary;
use fyrun_types::ReimsGpuConfig;
use std::sync::Arc;
pub type NativeReimsGpuBackend = fyrun_gpu_native::dylib::NativeReimsGpuBackend<Imports>;

/// Probes persistent GPU suspend capability from a trusted `reims_vgpu` library.
///
/// # Safety
/// The library must implement the pinned `reims_vgpu.h` ABI and native-caps v1 for present exports.
pub unsafe fn probe_persistent_suspend(
    library: Arc<HostLibrary>,
) -> crate::Result<fyrun_gpu_reims::PersistentSuspendCaps> {
    // SAFETY: Caller guarantees the pinned ABI and native-caps v1 contract.
    unsafe { fyrun_gpu_native::abi::probe_persistent_suspend(library) }
}

/// # Safety
/// The library must implement the pinned reims_vgpu.h ABI, including allocation,
/// callback and threading guarantees, and native-caps v1 for matching exports.
/// Use the same config as Machine::attach_gpu.
pub unsafe fn native_gpu_factory(
    library: Arc<HostLibrary>,
    cfg: ReimsGpuConfig,
    opts: NativeGpuOptions,
) -> BackendFactory {
    // SAFETY: Caller guarantees the pinned ABI contract.
    unsafe { native_gpu_factory_with_window(library, cfg, opts, None) }
}

/// # Safety
/// Same as [`native_gpu_factory`]. When `window` is `Some`, the native GPU library
/// owns presentation and invokes the registered window callbacks on its UI thread.
pub unsafe fn native_gpu_factory_with_window(
    library: Arc<HostLibrary>,
    cfg: ReimsGpuConfig,
    opts: NativeGpuOptions,
    window: Option<Arc<X86NativeWindow>>,
) -> BackendFactory {
    Box::new(move |host| {
        // SAFETY: Caller guarantees the pinned ABI. Retain one loader reference
        // per module for the process because native threads may outlive release.
        let api = unsafe { RvgVtable::load(&library) }?;
        // SAFETY: The create export was resolved from this library above.
        unsafe { fyrun_gpu_native::dylib::pin_module(api, library.clone()) }?;
        if let Some(window) = window {
            // SAFETY: The pinned library satisfies the vtable and native-caps v1 contract.
            let backend = unsafe {
                NativeReimsGpuBackend::attach_with_window(
                    api,
                    Some(library),
                    host,
                    &cfg,
                    opts,
                    move |ctx, modes, native| {
                        X86WindowRegistration::new(window, ctx, modes, native)
                            .map(|reg| Some(Box::new(reg) as Box<dyn Window>))
                    },
                )
            }?;
            return Ok(backend);
        }
        // SAFETY: The pinned library satisfies the vtable contract even after release.
        Ok(Arc::new(unsafe {
            NativeReimsGpuBackend::from_vtable(api, Some(library), host, &cfg, opts)
        }?))
    })
}
