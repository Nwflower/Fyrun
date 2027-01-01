//! ARM64 shared-section guest RAM import tests: `memory_map` + `memory_files`,
//! non-zero offsets, out-of-bounds/invalid rejection, and GPU-before-RAM teardown.
use super::fixture::{POOL, Trace, api, config};
use fyrun_gpu_reims::{DoorbellSite, ReimsGpuHost, ScanoutSpan};
use fyrun_host::SharedRegion;
use fyrun_machine_arm64::Arm64Machine;
use fyrun_machine_arm64::platform::{
    Arm64MachineBackends, Arm64MachineConfig, NativeArm64GpuLibrary, NativeArm64ReimsGpuBackend,
    RAM_BASE, ReimsGpuEndpoint, gpu_abi::*,
};
use fyrun_memory::{GuestMemoryManager, MemoryBacking};
use fyrun_types::{
    AddressRangeKind, Gpa, GuestMemory, HostRegionKind, MemoryProt, NotifierHandle, ReimsGpuConfig,
    VmmError,
};
use std::cell::Cell;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::Ordering::SeqCst;

struct Host;
impl ReimsGpuHost for Host {
    fn raise_interrupt(&self, _: u32) {}
    unsafe fn pool_add(&self, _: Gpa, _: NonNull<u8>, _: u64) {}
    fn pool_remove(&self, _: Gpa, _: u64) {}
    fn scanout_written(&self, _: u32, _: Option<ScanoutSpan>) -> bool {
        false
    }
    fn route_doorbell(&self, _: u64, _: DoorbellSite, _: u32, _: Option<NotifierHandle>) -> bool {
        false
    }
}

#[derive(Clone, Copy)]
struct ObservedImport {
    range_count: usize,
    gpa: u64,
    len: u64,
    host_va: usize,
    has_files: bool,
    #[cfg(windows)]
    file_handle: usize,
    #[cfg(target_os = "linux")]
    file_fd: i32,
    file_flags: u32,
    file_offset: u64,
}

thread_local! {
    static IMPORT_DELEGATE: Cell<Option<RvgVtable>> = const { Cell::new(None) };
    static OBSERVED_IMPORT: Cell<Option<ObservedImport>> = const { Cell::new(None) };
}

extern "C" fn capture_import_create(
    raw: *const RvgGraphicsDeviceConfig,
    out: *mut Handle,
) -> Status {
    // SAFETY: The adapter lends an initialized device config for the duration of create.
    let cfg = unsafe { &*raw };
    if cfg.memory_map.is_null() {
        return RVG_ERR_INVALID_ARGUMENT;
    }
    // SAFETY: Non-null map holds `range_count` valid ranges for the duration of create.
    let map = unsafe { &*cfg.memory_map };
    if map.range_count != 1 || map.ranges.is_null() {
        return RVG_ERR_INVALID_ARGUMENT;
    }
    // SAFETY: `range_count == 1` and `ranges` is non-null.
    let range = unsafe { &*map.ranges };
    let (has_files, file_flags, file_offset) = if cfg.memory_files.is_null() {
        (false, 0, 0)
    } else {
        // SAFETY: Non-null `memory_files` holds `range_count` entries matching `memory_map`.
        let file = unsafe { &*cfg.memory_files.cast::<RvgMemoryRangeFile>() };
        (true, file.flags, file.offset)
    };
    #[cfg(windows)]
    let file_handle = if cfg.memory_files.is_null() {
        0
    } else {
        // SAFETY: Non-null `memory_files` holds one `RvgMemoryRangeFile`.
        unsafe { (*cfg.memory_files.cast::<RvgMemoryRangeFile>()).handle as usize }
    };
    #[cfg(target_os = "linux")]
    let file_fd = if cfg.memory_files.is_null() {
        -1
    } else {
        // SAFETY: Non-null `memory_files` holds one `RvgMemoryRangeFile`.
        unsafe { (*cfg.memory_files.cast::<RvgMemoryRangeFile>()).fd }
    };
    OBSERVED_IMPORT.set(Some(ObservedImport {
        range_count: map.range_count,
        gpa: range.physical_address,
        len: range.physical_length,
        host_va: range.host_address as usize,
        has_files,
        #[cfg(windows)]
        file_handle,
        #[cfg(target_os = "linux")]
        file_fd,
        file_flags,
        file_offset,
    }));
    // Write a marker at offset +4 (bytes 0..2 are touched by `fixture::create`).
    if range.physical_length >= 8 && !range.host_address.is_null() {
        // SAFETY: Stopped VM owns the mapped RAM range exclusively during create.
        unsafe {
            fyrun_types::guest_mem_ops::guest_write_bytes(
                range.host_address.cast::<u8>().add(4),
                &0x56_54_4d_47_u32.to_le_bytes(),
            );
        }
    }
    let Some(delegate) = IMPORT_DELEGATE.take() else {
        return RVG_ERR_INVALID_ARGUMENT;
    };
    // SAFETY: Forward borrowed arguments unchanged to the static fixture.
    unsafe { (delegate.create)(raw, out) }
}

struct SharedSliceBacking {
    region: SharedRegion,
    extra_offset: u64,
    kind_override: Option<HostRegionKind>,
}

// SAFETY: `SharedRegion` owns a fixed page-aligned mapping for its entire lifetime.
unsafe impl MemoryBacking for SharedSliceBacking {
    fn as_ptr(&self) -> *mut u8 {
        self.region.as_ptr()
    }
    fn len(&self) -> usize {
        self.region.len()
    }
    fn host_region_kind(&self) -> HostRegionKind {
        self.kind_override
            .unwrap_or_else(|| self.region.region_kind())
    }
    fn backing_offset(&self) -> u64 {
        self.extra_offset
    }
}

#[test]
fn arm64_machine_imports_shared_section_map_and_files_and_releases_on_gpu_close() {
    let trace = Arc::new(Trace::default());
    let base = api(trace.clone());
    IMPORT_DELEGATE.set(Some(base));
    OBSERVED_IMPORT.set(None);
    let wrapped = RvgVtable {
        create: capture_import_create,
        ..base
    };
    let ram_size = 16 << 20;
    let cfg = Arm64MachineConfig::vmapple(ram_size).with_pool_room(POOL, config().pool_size);
    let backends = Arm64MachineBackends {
        // SAFETY: Static fixture exports follow the pinned ABI contract.
        native_gpu: Some(unsafe {
            NativeArm64GpuLibrary::from_static_vtable(wrapped, Default::default())
        }),
        ..Default::default()
    };
    let m = Arm64Machine::new_with_backends(cfg, backends).unwrap();
    let obs = OBSERVED_IMPORT.take().expect("create received memory_map");
    assert_eq!(obs.range_count, 1);
    assert_eq!(obs.gpa, RAM_BASE);
    assert_eq!(obs.len, ram_size);
    assert_ne!(obs.host_va, 0);
    assert_eq!(obs.host_va % 4096, 0);
    assert!(
        obs.has_files,
        "memory_files must be non-null for shared RAM"
    );
    assert_eq!(obs.file_flags, 0);
    assert_eq!(obs.file_offset, 0);
    #[cfg(windows)]
    assert!(obs.file_handle != 0 && obs.file_handle != usize::MAX);
    #[cfg(target_os = "linux")]
    assert!(obs.file_fd >= 0);

    let mut marker = [0u8; 4];
    m.memory().read_gpa(Gpa(RAM_BASE + 4), &mut marker).unwrap();
    assert_eq!(u32::from_le_bytes(marker), 0x56_54_4d_47);

    // Closing the GPU transport must immediately invoke native release BEFORE Arm64Machine drops.
    assert!(!trace.released.load(SeqCst));
    m.devices().gpu.transport().close().unwrap();
    assert!(
        trace.released.load(SeqCst),
        "native GPU release must run on transport close before machine teardown"
    );
    drop(m);
}

#[test]
fn arm64_subslice_import_preserves_nonzero_section_offset_and_rejects_invalid_bounds() {
    let layout = Arm64MachineConfig::new(RAM_BASE, 16 << 20)
        .memory_layout()
        .unwrap();

    // 1. Non-zero slice + lease offset inside a SharedRegion is reported accurately.
    let mem = GuestMemoryManager::empty(layout).unwrap();
    let shared = Arc::new(SharedSliceBacking {
        region: SharedRegion::new(0x20000).unwrap(),
        extra_offset: 0,
        kind_override: None,
    });
    let expected_kind = shared.host_region_kind();
    mem.map_region_slice(
        Gpa(RAM_BASE),
        shared,
        0x4000,
        0x1_0000,
        AddressRangeKind::Ram,
        MemoryProt::RWX,
        false,
    )
    .unwrap();
    // Sub-lease at +0x4000 inside the mapped region -> total section offset 0x8000.
    let sub_lease = mem.acquire_lease(Gpa(RAM_BASE + 0x4000), 0x8000).unwrap();
    assert_eq!(sub_lease.backing_offset(), Some(0x8000));
    let trace = Arc::new(Trace::default());
    let base = api(trace.clone());
    IMPORT_DELEGATE.set(Some(base));
    OBSERVED_IMPORT.set(None);
    let wrapped = RvgVtable {
        create: capture_import_create,
        ..base
    };
    // SAFETY: Static fixture exports with a valid shared-section sub-lease.
    let backend = unsafe {
        NativeArm64ReimsGpuBackend::from_vtable_with_ram(
            wrapped,
            None,
            Arc::new(Host),
            &config(),
            Default::default(),
            Some(sub_lease),
        )
    }
    .unwrap();
    let obs = OBSERVED_IMPORT.take().expect("sub-lease observed");
    assert_eq!(obs.gpa, RAM_BASE + 0x4000);
    assert_eq!(obs.len, 0x8000);
    assert!(obs.has_files);
    assert_eq!(obs.file_offset, 0x8000);
    assert_eq!(obs.file_flags, 0);
    match expected_kind {
        #[cfg(windows)]
        HostRegionKind::WindowsSection { raw_handle } => assert_eq!(obs.file_handle, raw_handle),
        #[cfg(target_os = "linux")]
        HostRegionKind::LinuxMemfd { raw_fd } => assert_eq!(obs.file_fd, raw_fd),
        _ => panic!("expected OS shared backing"),
    }
    let mut marker = [0u8; 4];
    mem.read_gpa(Gpa(RAM_BASE + 0x4004), &mut marker).unwrap();
    assert_eq!(u32::from_le_bytes(marker), 0x56_54_4d_47);
    drop(backend);
    assert!(trace.released.load(SeqCst));

    // 2. Reject out-of-bounds / invalid imports BEFORE invoking native create.
    let bad_cases: Vec<(
        u64,
        usize,
        MemoryProt,
        u64,
        Option<HostRegionKind>,
        ReimsGpuConfig,
    )> = vec![
        // Unaligned GPA length (4 KiB instead of 16 KiB).
        (RAM_BASE, 0x1000, MemoryProt::RW, 0, None, config()),
        // Read-only RAM lease.
        (RAM_BASE, 0x4000, MemoryProt::RO, 0, None, config()),
        // Overlaps GPU shared pool.
        (
            RAM_BASE,
            0x4000,
            MemoryProt::RW,
            0,
            None,
            ReimsGpuConfig {
                pool_base: Gpa(RAM_BASE),
                pool_size: 2 << 20,
                ..config()
            },
        ),
        // Unaligned backing offset (not 4 KiB multiple).
        (RAM_BASE, 0x4000, MemoryProt::RW, 0x800, None, config()),
        // Backing offset + length overflows u64.
        (
            RAM_BASE,
            0x4000,
            MemoryProt::RW,
            u64::MAX - 0xfff,
            None,
            config(),
        ),
        // Invalid OS handle / fd.
        #[cfg(windows)]
        (
            RAM_BASE,
            0x4000,
            MemoryProt::RW,
            0,
            Some(HostRegionKind::WindowsSection { raw_handle: 0 }),
            config(),
        ),
        #[cfg(windows)]
        (
            RAM_BASE,
            0x4000,
            MemoryProt::RW,
            0,
            Some(HostRegionKind::WindowsSection {
                raw_handle: usize::MAX,
            }),
            config(),
        ),
        #[cfg(target_os = "linux")]
        (
            RAM_BASE,
            0x4000,
            MemoryProt::RW,
            0,
            Some(HostRegionKind::LinuxMemfd { raw_fd: -1 }),
            config(),
        ),
    ];

    for (gpa, len, prot, extra_offset, kind_override, gpu_cfg) in bad_cases {
        let m = GuestMemoryManager::empty(layout).unwrap();
        let backing = Arc::new(SharedSliceBacking {
            region: SharedRegion::new(0x8000).unwrap(),
            extra_offset,
            kind_override,
        });
        m.map_region_slice(
            Gpa(gpa),
            backing,
            0,
            len as u64,
            AddressRangeKind::Ram,
            prot,
            false,
        )
        .unwrap();
        let lease = m.acquire_lease(Gpa(gpa), len).unwrap();
        let t = Arc::new(Trace::default());
        OBSERVED_IMPORT.set(None);
        let wrapped = RvgVtable {
            create: capture_import_create,
            ..api(t.clone())
        };
        // SAFETY: Static fixture; invalid lease must be rejected before calling create.
        let res = unsafe {
            NativeArm64ReimsGpuBackend::from_vtable_with_ram(
                wrapped,
                None,
                Arc::new(Host),
                &gpu_cfg,
                Default::default(),
                Some(lease),
            )
        };
        assert!(
            res.is_err(),
            "expected invalid import rejection for offset={extra_offset:#x}"
        );
        assert!(
            OBSERVED_IMPORT.take().is_none(),
            "native create must not be invoked for rejected RAM import"
        );
        assert!(!t.released.load(SeqCst));
    }

    // 3. ReimsGpuEndpoint::new_native rejects anonymous (non-shared) RAM backing.
    let anon_mem = Arc::new(GuestMemoryManager::new_ram(layout, 16 << 20).unwrap());
    let bus = Arc::new(fyrun_core::bus::DeviceBus::new());
    let gic = fyrun_machine_arm64::gic::GicV3::new(1, anon_mem.clone()).unwrap();
    let pci =
        fyrun_machine_arm64::platform::pcie::PciHost::new(&bus, anon_mem.clone(), gic, layout)
            .unwrap();
    let platform_cfg = Arm64MachineConfig::vmapple(16 << 20)
        .with_pool_room(POOL, config().pool_size)
        .platform;
    let t = Arc::new(Trace::default());
    // SAFETY: Static fixture; new_native must reject Anonymous backing before create.
    let lib = unsafe { NativeArm64GpuLibrary::from_static_vtable(api(t), Default::default()) };
    let res = ReimsGpuEndpoint::new_native(
        fyrun_devices::PciSlot::ReimsGraphics as u8,
        bus,
        anon_mem,
        &pci,
        &platform_cfg,
        lib,
    );
    let err = res.err();
    assert!(
        matches!(err, Some(VmmError::MemoryMap(ref msg)) if msg.contains("shared section")),
        "expected shared section requirement error, got {err:?}"
    );
}
