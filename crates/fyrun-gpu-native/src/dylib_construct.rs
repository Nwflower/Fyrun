//! Constructor paths for Q35 scoped RAM imports and ARM64 lease/window ownership.
use crate::{
    Result,
    abi::{
        Handle, RvgDisplayCoord, RvgExtensions, RvgMemoryMap, RvgMemoryRange, RvgMemoryRangeFile,
        RvgNativeExtensions, RvgVtable, x86,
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
use fyrun_types::{HostRegionKind, ReimsGpuConfig};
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
        let mut imported = RamImport::import(ram, cfg)?;
        let map = imported.as_ref().map(|imp| RvgMemoryMap {
            ranges: &imp.range,
            range_count: 1,
        });
        let files = imported
            .as_ref()
            .and_then(|imp| imp.file.as_ref())
            .map_or(ptr::null(), |f| ptr::from_ref(f).cast());
        let backend = prepared.create(cfg, map, files, window)?;
        if let Some(imp) = imported.as_mut() {
            imp.commit();
        }
        Ok(backend)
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

struct RamImportRegistry {
    retained: Vec<RegionLease>,
    failed_import_retained: bool,
}

impl RamImportRegistry {
    const fn new() -> Self {
        Self {
            retained: Vec::new(),
            failed_import_retained: false,
        }
    }

    fn retain(&mut self, lease: RegionLease) -> Result<()> {
        if self.failed_import_retained {
            return Err(device(
                "previous native GPU creation with guest RAM import failed in this process and its RAM mapping is conservatively retained; refusing additional RAM imports in the same process (restart or retry with --reims-gpu-ram-import off)",
            ));
        }
        self.retained.push(lease);
        Ok(())
    }

    fn mark_failed(&mut self) {
        self.failed_import_retained = true;
    }
}

struct FailedImportGuard<'a> {
    registry: &'a Mutex<RamImportRegistry>,
    armed: bool,
}

impl FailedImportGuard<'_> {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for FailedImportGuard<'_> {
    fn drop(&mut self) {
        if self.armed
            && let Ok(mut reg) = self.registry.lock()
        {
            reg.mark_failed();
        }
    }
}

// reims_vgpu.h: a GPU import may outlive both device and VM teardown.
static IMPORTS: Mutex<RamImportRegistry> = Mutex::new(RamImportRegistry::new());

struct RamImport {
    range: RvgMemoryRange,
    file: Option<RvgMemoryRangeFile>,
    guard: FailedImportGuard<'static>,
}

impl RamImport {
    fn commit(&mut self) {
        self.guard.disarm();
    }

    fn import(ram: Option<RegionLease>, cfg: &ReimsGpuConfig) -> Result<Option<Self>> {
        let Some(lease) = ram else {
            return Ok(None);
        };
        let start = lease.gpa().0;
        let len = lease.len() as u64;
        let end = start
            .checked_add(len)
            .ok_or_else(|| device("RAM overflow"))?;
        let pool_end = cfg
            .pool_base
            .0
            .checked_add(cfg.pool_size)
            .ok_or_else(|| device("GPU pool overflow"))?;
        let overlaps_pool = cfg.pool_size != 0 && start < pool_end && cfg.pool_base.0 < end;
        if start == 0
            || !lease.prot().read
            || !lease.prot().write
            || lease.is_empty()
            || lease.host_va() == 0
            || !lease.host_va().is_multiple_of(4096)
            || lease.host_va().checked_add(lease.len()).is_none()
            || !(start | end).is_multiple_of(0x4000)
            || overlaps_pool
        {
            return Err(device("invalid GPU RAM import"));
        }
        let offset = lease
            .backing_offset()
            .ok_or_else(|| device("RAM backing offset overflow"))?;
        let file = match lease.host_region_kind() {
            #[cfg(windows)]
            HostRegionKind::WindowsSection { raw_handle } => {
                if raw_handle == 0 || raw_handle == usize::MAX {
                    return Err(device("invalid native RAM section handle"));
                }
                if !offset.is_multiple_of(4096)
                    || offset.checked_add(len).is_none()
                    || (lease.backing_len() as u64) < len
                {
                    return Err(device("invalid native RAM section offset or bounds"));
                }
                Some(RvgMemoryRangeFile {
                    handle: raw_handle as Handle,
                    flags: 0,
                    offset,
                })
            }
            #[cfg(target_os = "linux")]
            HostRegionKind::LinuxMemfd { raw_fd } => {
                if raw_fd < 0 {
                    return Err(device("invalid native RAM memfd"));
                }
                if !offset.is_multiple_of(4096)
                    || offset.checked_add(len).is_none()
                    || (lease.backing_len() as u64) < len
                {
                    return Err(device("invalid native RAM memfd offset or bounds"));
                }
                Some(RvgMemoryRangeFile {
                    fd: raw_fd,
                    flags: 0,
                    offset,
                })
            }
            HostRegionKind::Anonymous => None,
            _ => return Err(device("unsupported native RAM backing kind")),
        };
        let range = RvgMemoryRange {
            physical_address: start,
            physical_length: len,
            host_address: lease.host_ptr().cast(),
        };
        IMPORTS
            .lock()
            .map_err(|_| device("RAM import registry poisoned"))?
            .retain(lease)?;
        Ok(Some(Self {
            range,
            file,
            guard: FailedImportGuard {
                registry: &IMPORTS,
                armed: true,
            },
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fyrun_memory::GuestMemoryManager;
    use fyrun_types::{Gpa, MemoryLayout};

    #[test]
    fn failed_import_registry_retains_single_lease_and_blocks_accumulation() {
        let layout = MemoryLayout::vmapple_arm64();
        let make_lease = || {
            let mem = GuestMemoryManager::new_ram(layout, 0x4000).unwrap();
            mem.acquire_lease(Gpa(layout.high_ram_base), 0x4000)
                .unwrap()
        };
        let reg = Mutex::new(RamImportRegistry::new());
        {
            reg.lock().unwrap().retain(make_lease()).unwrap();
            let _guard = FailedImportGuard {
                registry: &reg,
                armed: true,
            };
            // Drop without disarming simulates native create failure.
        }
        assert_eq!(reg.lock().unwrap().retained.len(), 1);
        for _ in 0..3 {
            let err = reg
                .lock()
                .unwrap()
                .retain(make_lease())
                .expect_err("subsequent import after failure must be rejected");
            let msg = err.to_string();
            assert!(msg.contains("conservatively retained"), "{msg}");
            assert!(msg.contains("--reims-gpu-ram-import off"), "{msg}");
        }
        assert_eq!(
            reg.lock().unwrap().retained.len(),
            1,
            "consecutive failures must retain at most one lease"
        );
    }
}
