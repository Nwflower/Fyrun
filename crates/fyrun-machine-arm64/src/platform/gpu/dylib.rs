//! ARM64 machine policy for the native reims-graphics C backend.
use crate::platform::{
    gpu_abi::*,
    gpu_window::{NativeWindow, WindowRegistration},
};
use fyrun_gpu_native::dylib::{Arm64Exports, Window};
pub use fyrun_gpu_native::dylib::{NativeArm64GpuOptions, NativeArm64ReimsGpuBackend};
use fyrun_gpu_reims::BackendFactory;
use fyrun_host::HostLibrary;
use fyrun_memory::RegionLease;
use fyrun_types::{ReimsGpuConfig, VmmError};
use std::sync::Arc;

pub(in crate::platform) type Result<T> = std::result::Result<T, VmmError>;
pub(in crate::platform) fn device(error: impl ToString) -> VmmError {
    VmmError::Device(format!("ARM64 GPU: {}", error.to_string()))
}

/// A trusted ABI binding. Guest RAM import (with shared section backing) is enabled by
/// default so the graphics library can service `SURFACE_PAGES` and VideoToolbox `VT_MESSAGE`.
pub struct NativeArm64GpuLibrary {
    exports: Arm64Exports,
    pub display: Option<(u32, u32)>,
    pub window: Option<Arc<NativeWindow>>,
    pub import_guest_ram: bool,
}

impl NativeArm64GpuLibrary {
    /// # Safety
    /// Every matching export must implement the pinned reims_vgpu.h ABI including
    /// thread, callback, guest memory and allocation lifetime guarantees.
    /// Matching optional symbols must implement native-caps v1.
    pub unsafe fn new(library: Arc<HostLibrary>, options: NativeArm64GpuOptions) -> Result<Self> {
        if options.connected_displays != 0 {
            return Err(device("ARM64 does not support a connected display mask"));
        }
        // SAFETY: The caller guarantees signatures. Resolve all exports before allocating RAM.
        let api = unsafe { RvgVtable::load(&library) }?;
        // SAFETY: The same pinned module owns all optional exports.
        let native = unsafe { RvgNativeExtensions::load(&library) };
        let ext = unsafe { RvgExtensions::load(&library) };
        Ok(Self::bind(api, Some(library), options, native, ext))
    }

    fn bind(
        api: RvgVtable,
        library: Option<Arc<HostLibrary>>,
        options: NativeArm64GpuOptions,
        native: RvgNativeExtensions,
        ext: RvgExtensions,
    ) -> Self {
        Self {
            exports: Arm64Exports {
                api,
                library,
                opts: options,
                native,
                ext,
            },
            display: None,
            window: None,
            import_guest_ram: true,
        }
    }

    /// Bind a statically linked implementation instead of resolving dynamic symbols.
    ///
    /// # Safety
    /// All exports must satisfy the pinned ABI and remain executable for the entire process.
    pub unsafe fn from_static_vtable(api: RvgVtable, options: NativeArm64GpuOptions) -> Self {
        Self::bind(api, None, options, Default::default(), Default::default())
    }

    /// # Safety
    /// The extensions must share this binding's ABI, device and module lifetime.
    pub unsafe fn with_native_extensions(mut self, native: RvgNativeExtensions) -> Self {
        self.exports.native = native;
        self
    }

    /// # Safety
    /// The display extensions must share this binding's ABI, device and module lifetime.
    pub unsafe fn with_extensions(mut self, ext: RvgExtensions) -> Self {
        self.exports.ext = ext;
        self
    }

    pub(in crate::platform) fn factory(
        self,
        cfg: ReimsGpuConfig,
        ram: Option<RegionLease>,
        captured: Option<Arc<std::sync::OnceLock<Arc<NativeArm64ReimsGpuBackend>>>>,
    ) -> BackendFactory {
        Box::new(move |host| {
            // SAFETY: Only the trusted constructors above can bind these exports.
            // The window uses the device cookie and RAM belongs to this machine.
            let gpu = unsafe {
                self.exports.attach(host, &cfg, ram, |ctx, modes, api| {
                    self.window
                        .map(|window| {
                            WindowRegistration::new(window, ctx, modes, api)
                                .map(|registration| Box::new(registration) as Box<dyn Window>)
                        })
                        .transpose()
                })
            }?;
            if let Some(slot) = captured {
                let _ = slot.set(gpu.clone());
            }
            Ok(gpu)
        })
    }
}

/// # Safety
/// The supplied module must satisfy NativeArm64GpuLibrary::new's contract.
/// Use the same configuration for the PCI transport.
pub unsafe fn arm64_native_gpu_factory(
    library: Arc<HostLibrary>,
    cfg: ReimsGpuConfig,
    opts: NativeArm64GpuOptions,
) -> BackendFactory {
    Box::new(move |host| {
        // SAFETY: Caller guarantees the pinned ABI. No process-lifetime RAM import.
        let binding = unsafe { NativeArm64GpuLibrary::new(library, opts) }?;
        binding.factory(cfg, None, None)(host)
    })
}
