//! Constructor paths for Q35 scoped RAM imports and ARM64 lease/window ownership.
use crate::{
    Result,
    abi::{
        Handle, RvgDisplayCoord, RvgExtensions, RvgMemoryMap, RvgMemoryRange, RvgNativeExtensions,
        RvgVtable, x86,
    },
    device,
    dylib::{
        Binding, NativeArm64GpuOptions, NativeArm64ReimsGpuBackend, NativeGpuOptions,
        NativeReimsGpuBackend, Window, X86Imports, pin_module,
    },
};
use fyrun_gpu_reims::{ReimsGpuBackend, ReimsGpuHost};
use fyrun_host::HostLibrary;
use fyrun_memory::RegionLease;
use fyrun_types::ReimsGpuConfig;
use std::{
    ptr,
    sync::{Arc, Mutex},
};

impl<I: X86Imports> NativeReimsGpuBackend<I> {
    /// Construct with a static in-process ABI or a separately pinned module.
    ///
    /// # Safety
    /// All entries must implement the pinned ABI and remain executable for any
    /// late native threads. BAR and pool storage must obey ReimsGpuBackend's
    /// lifetime, alignment, exclusivity and concurrency requirements.
    /// Matching optional symbols must implement native-caps v1 for this device.
    pub unsafe fn from_vtable(
        api: x86::RvgVtable,
        library: Option<Arc<HostLibrary>>,
        host: Arc<dyn ReimsGpuHost>,
        cfg: &ReimsGpuConfig,
        opts: NativeGpuOptions,
    ) -> Result<Self> {
        let ext = if let Some(lib) = &library {
            // SAFETY: The supplied library implements the pinned ABI for present exports.
            unsafe { RvgExtensions::load(lib) }
        } else {
            RvgExtensions::default()
        };
        // SAFETY: Same module lifetime and function signatures as required by the caller.
        unsafe { Self::from_vtable_with_extensions(api, ext, library, host, cfg, opts) }
    }

    /// # Safety
    /// The vtable and extensions must implement the pinned ABI, including
    /// late callbacks and process-lifetime exports for final quiescence.
    /// Matching optional symbols must implement native-caps v1 for this device.
    pub unsafe fn from_vtable_with_extensions(
        api: x86::RvgVtable,
        ext: RvgExtensions,
        library: Option<Arc<HostLibrary>>,
        host: Arc<dyn ReimsGpuHost>,
        cfg: &ReimsGpuConfig,
        opts: NativeGpuOptions,
    ) -> Result<Self> {
        // SAFETY: Caller guarantees native-caps v1 for any matching exports.
        let native = library
            .as_ref()
            .map(|lib| unsafe { RvgNativeExtensions::load(lib) })
            .unwrap_or_default();
        // SAFETY: The module accompanies its symbols through device creation and release.
        unsafe { Self::create(api, native, library, host, cfg, opts, ext) }
    }

    /// Bind static native-caps v1 exports without a loader.
    ///
    /// # Safety
    /// As for from_vtable, all functions must stay live, implement the specified
    /// ABI and agree on device ownership and callback lifetimes.
    pub unsafe fn from_static_with_native_extensions(
        api: x86::RvgVtable,
        native: RvgNativeExtensions,
        host: Arc<dyn ReimsGpuHost>,
        cfg: &ReimsGpuConfig,
        opts: NativeGpuOptions,
    ) -> Result<Self> {
        // SAFETY: Caller guarantees process-lifetime static exports and matching ABIs.
        unsafe { Self::create(api, native, None, host, cfg, opts, RvgExtensions::default()) }
    }

    /// Construct with a native `reims_vgpu` GPU window registration and install native hooks.
    ///
    /// # Safety
    /// As for `from_vtable`. The window registration must use the provided cookie and remain
    /// registered until `unregister` runs before native release.
    pub unsafe fn attach_with_window(
        api: x86::RvgVtable,
        library: Option<Arc<HostLibrary>>,
        host: Arc<dyn ReimsGpuHost>,
        cfg: &ReimsGpuConfig,
        opts: NativeGpuOptions,
        register: impl FnOnce(
            Handle,
            &[RvgDisplayCoord],
            &RvgNativeExtensions,
        ) -> Result<Option<Box<dyn Window>>>,
    ) -> Result<Arc<Self>>
    where
        I: 'static,
    {
        let ext = if let Some(lib) = &library {
            // SAFETY: The supplied library implements the pinned ABI for present exports.
            unsafe { RvgExtensions::load(lib) }
        } else {
            RvgExtensions::default()
        };
        let native = library
            .as_ref()
            .map(|lib| {
                // SAFETY: Caller guarantees native-caps v1 for any matching exports.
                unsafe { RvgNativeExtensions::load(lib) }
            })
            .unwrap_or_default();
        let restore = opts.loads_snapshot;
        let binding = Binding {
            api,
            native,
            library,
            ext,
            opts,
        };
        let prepared = binding.prepare(host.clone(), cfg, false)?;
        let window = register(
            prepared.table.ctx,
            &prepared.modes,
            &prepared.binding.native,
        )?;
        let imports = I::new(&host)?;
        let backend = Arc::new(prepared.create(cfg, imports.map(), imports.files(), window)?);
        imports.publish(&backend.device)?;
        if let Some(window) = &backend.device.window {
            let set = backend.device.native.set_native_hooks;
            let gpu_dyn: Arc<dyn ReimsGpuBackend> = backend.clone();
            // SAFETY: The device holds this registration and its exports through release.
            unsafe { window.install(&gpu_dyn, backend.h(), set, restore) }?;
            backend.device.callbacks.check()?;
        }
        Ok(backend)
    }

    unsafe fn create(
        api: x86::RvgVtable,
        native: RvgNativeExtensions,
        library: Option<Arc<HostLibrary>>,
        host: Arc<dyn ReimsGpuHost>,
        cfg: &ReimsGpuConfig,
        opts: NativeGpuOptions,
        ext: RvgExtensions,
    ) -> Result<Self> {
        let binding = Binding {
            api,
            native,
            library,
            ext,
            opts,
        };
        let prepared = binding.prepare(host.clone(), cfg, false)?;
        let imports = I::new(&host)?;
        let backend = prepared.create(cfg, imports.map(), imports.files(), None)?;
        imports.publish(&backend.device)?;
        Ok(backend)
    }
}

/// Required and optional exports resolved together by the ARM64 machine.
pub struct Arm64Exports {
    pub api: RvgVtable,
    pub library: Option<Arc<HostLibrary>>,
    pub native: RvgNativeExtensions,
    pub ext: RvgExtensions,
    pub opts: NativeArm64GpuOptions,
}

impl Arm64Exports {
    /// # Safety
    /// Exports must satisfy the pinned ABI, including late callbacks and RAM
    /// ownership. The window must use the provided cookie and remain registered
    /// until the device removes its hooks. The lease must cover this VM's RAM.
    pub unsafe fn attach(
        self,
        host: Arc<dyn ReimsGpuHost>,
        cfg: &ReimsGpuConfig,
        ram: Option<RegionLease>,
        register: impl FnOnce(
            Handle,
            &[RvgDisplayCoord],
            &RvgNativeExtensions,
        ) -> Result<Option<Box<dyn Window>>>,
    ) -> Result<Arc<NativeArm64ReimsGpuBackend>> {
        let restore = self.opts.loads_snapshot;
        let gpu = Arc::new(self.create(host, cfg, ram, register)?);
        if let Some(window) = &gpu.device.window {
            let set = gpu.device.native.set_native_hooks;
            let gpu_dyn: Arc<dyn ReimsGpuBackend> = gpu.clone();
            // SAFETY: The device holds this registration and its exports through release.
            unsafe { window.install(&gpu_dyn, gpu.h(), set, restore) }?;
            gpu.device.callbacks.check()?;
        }
        Ok(gpu)
    }

    fn create(
        self,
        host: Arc<dyn ReimsGpuHost>,
        cfg: &ReimsGpuConfig,
        ram: Option<RegionLease>,
        register: impl FnOnce(
            Handle,
            &[RvgDisplayCoord],
            &RvgNativeExtensions,
        ) -> Result<Option<Box<dyn Window>>>,
    ) -> Result<NativeArm64ReimsGpuBackend> {
        let Self {
            api,
            native,
            ext,
            library,
            opts,
        } = self;
        let binding = Binding {
            api,
            native,
            library,
            opts,
            ext,
        };
        let prepared = binding.prepare(host, cfg, true)?;
        if let Some(lib) = &prepared.binding.library {
            // SAFETY: The trusted ARM64 binding pairs the library and exports.
            unsafe { pin_module(api, lib.clone()) }?;
        }
        let window = register(prepared.table.ctx, &prepared.modes, &native)?;
        let range = RvgMemoryRange::import(ram, cfg)?;
        let map = range.as_ref().map(|range| RvgMemoryMap {
            ranges: range,
            range_count: 1,
        });
        prepared.create(cfg, map, ptr::null(), window)
    }
}

impl NativeArm64ReimsGpuBackend {
    /// Construct with a static in-process ABI or a separately pinned module.
    ///
    /// # Safety
    /// All entries must implement the pinned ABI and remain executable for any
    /// late native threads. BAR and pool storage must obey ReimsGpuBackend's
    /// lifetime, alignment, exclusivity and concurrency requirements.
    /// Matching optional symbols must implement native-caps v1 for this device.
    pub unsafe fn from_vtable(
        api: RvgVtable,
        library: Option<Arc<HostLibrary>>,
        host: Arc<dyn ReimsGpuHost>,
        cfg: &ReimsGpuConfig,
        opts: NativeArm64GpuOptions,
    ) -> Result<Self> {
        // SAFETY: The caller guarantees the ABI and storage lifetime. No guest RAM import.
        unsafe { Self::from_vtable_with_ram(api, library, host, cfg, opts, None) }
    }

    /// # Safety
    /// Same as from_vtable. Any lease must cover ordinary guest RAM for this machine.
    /// The lease will be pinned until process exit, even if native creation fails.
    pub unsafe fn from_vtable_with_ram(
        api: RvgVtable,
        library: Option<Arc<HostLibrary>>,
        host: Arc<dyn ReimsGpuHost>,
        cfg: &ReimsGpuConfig,
        opts: NativeArm64GpuOptions,
        ram: Option<RegionLease>,
    ) -> Result<Self> {
        // SAFETY: Caller guarantees native-caps v1 and pinned extensions for any matching exports.
        let native = library
            .as_ref()
            .map(|lib| unsafe { RvgNativeExtensions::load(lib) })
            .unwrap_or_default();
        let ext = library
            .as_ref()
            .map(|lib| unsafe { RvgExtensions::load(lib) })
            .unwrap_or_default();
        Arm64Exports {
            api,
            library,
            opts,
            native,
            ext,
        }
        .create(host, cfg, ram, |_, _, _| Ok(None))
    }

    /// Bind static native-caps v1 exports without a loader.
    ///
    /// # Safety
    /// As for from_vtable, all functions must stay live, implement the specified
    /// ABI and agree on device ownership and callback lifetimes.
    pub unsafe fn from_static_with_native_extensions(
        api: RvgVtable,
        native: RvgNativeExtensions,
        host: Arc<dyn ReimsGpuHost>,
        cfg: &ReimsGpuConfig,
        opts: NativeArm64GpuOptions,
    ) -> Result<Self> {
        Arm64Exports {
            api,
            library: None,
            opts,
            native,
            ext: RvgExtensions::default(),
        }
        .create(host, cfg, None, |_, _, _| Ok(None))
    }
}

impl RvgMemoryRange {
    fn import(ram: Option<RegionLease>, cfg: &ReimsGpuConfig) -> Result<Option<Self>> {
        let range = ram.as_ref().map(|lease| RvgMemoryRange {
            physical_address: lease.gpa().0,
            physical_length: lease.len() as u64,
            host_address: lease.host_ptr().cast(),
        });
        if let Some(lease) = ram {
            let start = lease.gpa().0;
            let end = start
                .checked_add(lease.len() as u64)
                .ok_or_else(|| device("RAM overflow"))?;
            if !lease.prot().read
                || !lease.prot().write
                || lease.is_empty()
                || !lease.host_va().is_multiple_of(4096)
                || !(start | end).is_multiple_of(0x4000)
                || (start < cfg.pool_base.0 + cfg.pool_size && cfg.pool_base.0 < end)
            {
                return Err(device("invalid GPU RAM import"));
            }
            // reims_vgpu.h: a GPU import may outlive both device and VM teardown.
            static IMPORTS: Mutex<Vec<RegionLease>> = Mutex::new(Vec::new());
            IMPORTS
                .lock()
                .map_err(|_| device("RAM import registry poisoned"))?
                .push(lease);
        }
        Ok(range)
    }
}
