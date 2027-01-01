//! Ambrosia firmware accesses and the vmapple PCI path, without a proprietary CI fixture.
use fyrun_gpu_reims::MockReimsGpuBackend;
use fyrun_machine_arm64::{
    gic::v2m::GICV2M_SETSPI_NS,
    platform::{Arm64Machine, Arm64MachineBackends, Arm64MachineConfig, PCI_MMIO_BASE, RAM_BASE},
};
use fyrun_storage::MemoryImageBackend;
use fyrun_types::{Gpa, GuestMemory};
use std::sync::Arc;

const CFG: u64 = 0x0040_0000;
const BDIF: u64 = 0x3000_0000;
const ROOT: u64 = BDIF + 0x408;
const AUX: u64 = ROOT + 0x10000;
const RAM: u64 = 16 << 20;
const ECID: u64 = 0x1122_3344_5566_7788;
const BAR0: u64 = PCI_MMIO_BASE;
const BAR2: u64 = 0x8000_0000;
const BAR4: u64 = BAR0 + 0x40_0000;
const TABLE: u64 = BAR0 + 0x800;

fn machine(backends: Arm64MachineBackends) -> Arm64Machine {
    let cfg = Arm64MachineConfig::vmapple(RAM)
        .with_vcpus(2)
        .with_serial("REIMSJ25");
    Arm64Machine::new_with_backends(cfg, backends).unwrap()
}

#[test]
fn cfg_matches_firmware_load_widths_and_serial_padding() {
    let mut m = machine(Arm64MachineBackends {
        vmapple_ecid: ECID,
        ..Default::default()
    });
    assert_eq!(m.read_u64(CFG + 0x20).unwrap(), RAM);
    assert_eq!(m.read_u32(CFG + 4).unwrap(), 2);
    assert_eq!(m.read_u64(CFG + 0x18).unwrap(), ECID);
    for offset in [0x510, 0x518, 0x508] {
        assert_eq!(m.read_u64(CFG + offset).unwrap(), 0);
    }
    assert_eq!(m.read_u64(CFG + 0x500).unwrap().to_le_bytes(), *b"REIMSJ25");
    assert_eq!(m.read_u64(CFG + 0x584).unwrap().to_le_bytes(), *b"Apple M1");
}

// The firmware puts the GPT entries at a byte-aligned GPA, even across 16 KiB pages.
const DST: u64 = RAM_BASE + 0x4000 + 0xb7;
fn dma(m: &mut Arm64Machine, bell: u64, lba: u32, len: u32, dst: u64) -> u8 {
    let req = RAM_BASE + 0x1000;
    let desc = [
        req + 64,
        16,
        dst,
        (0x30001 << 32) | u64::from(len),
        req + 80,
        1,
    ];
    for (i, word) in desc.into_iter().enumerate() {
        m.write_u64(req + i as u64 * 8, word).unwrap();
    }
    m.write_u64(req + 64, 0).unwrap();
    m.write_u64(req + 72, u64::from(lba)).unwrap();
    m.write_u8(req + 80, 0xff).unwrap();
    m.write_u64(bell, req).unwrap();
    m.read_u8(req + 80).unwrap()
}

#[test]
fn bdif_root_and_aux_keep_512_byte_lbas_and_reject_partial_dma() {
    let mut root: Vec<_> = (0..48u8).flat_map(|n| [n; 512]).collect();
    root[512..520].copy_from_slice(b"EFI PART");
    root[40 * 512 + 32..40 * 512 + 36].copy_from_slice(b"NXSB");
    let mut m = machine(Arm64MachineBackends {
        virtio_blk_disk: Some(Arc::new(MemoryImageBackend::new(root.clone()).unwrap())),
        vmapple_aux_disk: Some(Arc::new(MemoryImageBackend::new(vec![0xad; 1024]).unwrap())),
        ..Default::default()
    });
    for (lba, len) in [(1, 512), (2, 16384), (40, 4096)] {
        assert_eq!(dma(&mut m, ROOT, lba, len, DST), 0);
        let mut bytes = vec![0; len as usize];
        m.memory().read_gpa(Gpa(DST), &mut bytes).unwrap();
        let start = lba as usize * 512;
        assert_eq!(bytes, root[start..start + len as usize]);
    }
    assert_eq!(dma(&mut m, AUX, 1, 512, DST), 0);
    for (bell, lba, len) in [(AUX, 1, 1024), (ROOT, 47, 1024), (ROOT, u32::MAX, 512)] {
        assert_eq!(dma(&mut m, bell, lba, len, DST), 1);
        let mut bytes = [0; 512];
        m.memory().read_gpa(Gpa(DST), &mut bytes).unwrap();
        assert_eq!(bytes, [0xad; 512]);
    }
    let end = RAM_BASE + RAM;
    m.write_u32(end - 4, 0x1234).unwrap();
    assert_eq!(dma(&mut m, ROOT, 1, 512, end - 4), 1);
    assert_eq!(m.read_u32(end - 4).unwrap(), 0x1234);
    assert_eq!(m.vmapple().unwrap().bdif.dma_faults(), 0);
    m.write_u64(AUX, end - 4).unwrap();
    assert_eq!(m.vmapple().unwrap().bdif.dma_faults(), 1);
}

fn configure_pci(m: &mut Arm64Machine) {
    let ecam = m.config().address_map().ecam + (4 << 15);
    assert_eq!(m.read_u32(ecam).unwrap(), 0x5247_1234);
    for (off, addr, mask, flags) in [
        (0x10, BAR0, 0xffff_f000, 0),
        (0x18, BAR2, 0xc000_000c, 0xc),
        (0x20, BAR4, 0xffc0_0000, 0),
        // Connected displays and BAR5 are x86-only. Both sizing and assignment must read zero.
        (0x24, 0xc000_0000, 0, 0),
    ] {
        m.write_u32(ecam + off, u32::MAX).unwrap();
        assert_eq!(m.read_u32(ecam + off).unwrap(), mask);
        m.write_u32(ecam + off, addr as u32).unwrap();
        let expected = if mask == 0 { 0 } else { addr as u32 | flags };
        assert_eq!(m.read_u32(ecam + off).unwrap(), expected);
    }
    m.write_u16(ecam + 4, 6).unwrap();
    assert_eq!(m.read_u16(ecam + 4).unwrap(), 6);
    assert_eq!(m.read_u8(ecam + 0x34).unwrap(), 0x40);
    assert_eq!(m.read_u8(ecam + 0x40).unwrap(), 0x11);
    assert_eq!(m.read_u32(ecam + 0x44).unwrap(), 0x800);
    assert_eq!(m.read_u32(TABLE + 12).unwrap(), 1);
    m.write_u64(TABLE, GICV2M_SETSPI_NS).unwrap();
    m.write_u32(TABLE + 8, 160).unwrap();
    m.write_u32(TABLE + 12, 0).unwrap();
    m.write_u16(ecam + 0x42, 0x8000).unwrap();
    assert_eq!(m.read_u16(ecam + 0x42).unwrap(), 0x8000);
    assert_eq!(m.read_u64(TABLE).unwrap(), GICV2M_SETSPI_NS);
    assert_eq!(m.read_u64(TABLE + 8).unwrap(), 160);
    assert_eq!(m.read_u32(BAR4).unwrap(), 0);
    let old = m.read_u32(BAR2).unwrap();
    m.write_u32(BAR2, !old).unwrap();
    assert_eq!(m.read_u32(BAR2).unwrap(), !old);
    m.write_u32(BAR2, old).unwrap();
}

#[test]
fn masked_gpu_vector_replays_once_to_vmapple_gicv2m() {
    let mut m = machine(Default::default());
    configure_pci(&mut m);
    let pending = m.config().address_map().gicd + 0x214;
    m.write_u32(TABLE + 12, 1).unwrap();
    m.write_u32(BAR0 + MockReimsGpuBackend::INTERRUPT, 1)
        .unwrap();
    assert_eq!(m.read_u32(BAR0 + 0xc00).unwrap(), 1);
    assert_eq!(m.read_u32(pending).unwrap() & 1, 0);
    m.write_u32(TABLE + 12, 0).unwrap();
    assert_eq!(m.read_u32(BAR0 + 0xc00).unwrap(), 0);
    assert_eq!(m.read_u32(pending).unwrap() & 1, 1);
    m.write_u32(pending + 0x80, 1).unwrap();
    m.write_u32(TABLE + 12, 0).unwrap();
    assert_eq!(m.read_u32(pending).unwrap() & 1, 0);
}

#[cfg(windows)]
mod native {
    use super::*;
    use fyrun_host::HostLibrary;
    use fyrun_machine_arm64::platform::{
        NativeArm64GpuLibrary,
        gpu_abi::{
            RVG_GUEST_ARCH_ARM64, RVG_OK, RvgGraphicsDeviceConfig, RvgNativeExtensions, RvgVtable,
        },
    };

    fn handles() -> u32 {
        use std::os::windows::io::RawHandle;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentProcess() -> RawHandle;
            fn GetProcessHandleCount(process: RawHandle, count: *mut u32) -> i32;
        }
        let mut count = 0;
        // SAFETY: The pseudo-handle is borrowed and count is writable for the duration of the call.
        assert_ne!(
            unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) },
            0
        );
        count
    }

    // Control for process-global driver state. No VMM, callback, window, or imported memory.
    fn direct_cycle(api: &RvgVtable) {
        // SAFETY: This repr(C) config contains only integers and nullable raw pointers.
        // The ABI accepts zero defaults for all fields except size and guest selection here.
        let mut config: RvgGraphicsDeviceConfig = unsafe { std::mem::zeroed() };
        config.struct_size = size_of::<RvgGraphicsDeviceConfig>() as u32;
        config.guest_arch = RVG_GUEST_ARCH_ARM64;
        config.display_count = 1;
        let mut h = std::ptr::null_mut();
        // SAFETY: The pinned DLL borrows config and the distinct writable handle slot for create.
        let code = unsafe { (api.create)(&config, &mut h) };
        assert_eq!(code, RVG_OK);
        assert!(!h.is_null());
        // SAFETY: Unique live handle from this module. No mappings or outstanding users.
        unsafe { (api.release)(h) };
    }

    const SURFACE_PAGES_LO: u32 = 1 << 0;
    const PAGES_16K_HI: u32 = 1 << 2;
    const QUIET_SCHEDULED: u32 = 1 << 3;
    const VT_MESSAGES_HI: u32 = 1 << 20;

    struct ProbeFeatures {
        lo: u32,
        hi: u32,
    }

    fn probe(lib: &Arc<HostLibrary>, import_guest_ram: bool) -> ProbeFeatures {
        // SAFETY: The opt-in DLL must implement reims_vgpu.h. The test retains it through exit.
        let mut gpu =
            unsafe { NativeArm64GpuLibrary::new(lib.clone(), Default::default()) }.unwrap();
        gpu.import_guest_ram = import_guest_ram;
        let mut m = machine(Arm64MachineBackends {
            native_gpu: Some(gpu),
            ..Default::default()
        });
        assert!(m.devices().gpu.mock_backend().is_none());
        let ram_lease = m.memory().acquire_lease(Gpa(RAM_BASE), 0x4000).unwrap();
        if import_guest_ram {
            assert_ne!(
                ram_lease.host_region_kind(),
                fyrun_types::HostRegionKind::Anonymous,
                "import_guest_ram=on must back guest RAM with a shared section"
            );
        } else {
            assert_eq!(
                ram_lease.host_region_kind(),
                fyrun_types::HostRegionKind::Anonymous,
                "import_guest_ram=off must keep anonymous guest RAM"
            );
        }
        drop(ram_lease);
        configure_pci(&mut m);
        eprintln!(
            "00:04.0 1234:5247 import_guest_ram={import_guest_ram} BAR0={BAR0:#x} BAR2={BAR2:#x} BAR4={BAR4:#x} BAR5=absent MSI-X[0]=0x1fff0040/160"
        );
        let magic = m.read_u32(BAR0).unwrap();
        let version = m.read_u32(BAR0 + 4).unwrap();
        let lo = m.read_u32(BAR0 + 8).unwrap();
        let hi = m.read_u32(BAR0 + 12).unwrap();
        let ext = m.read_u32(BAR0 + 0x58).unwrap();
        eprintln!(
            "RGFX magic={magic:#010x} version={version} features=0x{hi:08x}{lo:08x} ext={ext:#010x} SURFACE_PAGES={} VT_MESSAGES={}",
            lo & SURFACE_PAGES_LO != 0,
            hi & VT_MESSAGES_HI != 0
        );
        assert_eq!((magic, version), (0x5846_4752, 3));
        assert_eq!(ext & (1 << 4), 0, "ARM64 cannot use DISPLAY_CONNECT");
        if import_guest_ram {
            assert_ne!(
                lo & SURFACE_PAGES_LO,
                0,
                "shared section RAM import must enable SURFACE_PAGES"
            );
        } else {
            assert_eq!(
                lo & SURFACE_PAGES_LO,
                0,
                "disabled RAM import must not advertise SURFACE_PAGES"
            );
        }
        assert_ne!(lo & QUIET_SCHEDULED, 0);
        // wire.rs: a 16 KiB page requirement is a host import property, not an ISA flag.
        // Ask for it even if absent and check the driver's accepted bits, plus a positive take.
        m.write_u32(BAR0 + 0x28, PAGES_16K_HI).unwrap();
        m.write_u32(BAR0 + 0x24, QUIET_SCHEDULED).unwrap();
        let taken_hi = m.read_u32(BAR0 + 0x28).unwrap();
        let taken_lo = m.read_u32(BAR0 + 0x24).unwrap();
        eprintln!(
            "PAGES_16K offered={} accepted={} driver=0x{taken_hi:08x}{taken_lo:08x}",
            hi & PAGES_16K_HI != 0,
            taken_hi & PAGES_16K_HI != 0
        );
        assert_eq!(taken_hi, hi & PAGES_16K_HI);
        assert_eq!(taken_lo, QUIET_SCHEDULED);
        let transport = m.devices().gpu.transport();
        assert!(transport.fault().is_none());
        let weak = Arc::downgrade(transport);
        transport.close().unwrap();
        drop(m);
        assert!(
            weak.upgrade().is_none(),
            "PCI transport survived machine teardown"
        );
        ProbeFeatures { lo, hi }
    }

    fn run_real_dll_probe(import_guest_ram: bool, require_vt_messages: bool) {
        let path = std::env::var_os("REIMS_ARM64_REAL_VGPU_DLL").unwrap();
        let lib = Arc::new(HostLibrary::open(std::fs::canonicalize(path).unwrap()).unwrap());
        // SAFETY: The caller opts into the pinned reims_vgpu.h ABI. lib outlives all calls.
        let api = unsafe { RvgVtable::load(&lib) }.unwrap();
        // SAFETY: The explicitly trusted native-caps v1 exports belong to lib, held until return.
        let e = unsafe { RvgNativeExtensions::load(&lib) };
        eprintln!("rvg_graphics_abi_caps={}", e.abi_caps.is_some());
        for (suffix, present) in [
            (
                "persistent_suspend_caps",
                e.persistent_suspend_caps.is_some(),
            ),
            ("vram_budget", e.vram_budget.is_some()),
            ("set_fullscreen", e.set_fullscreen.is_some()),
            ("set_exit_hotkey", e.set_exit_hotkey.is_some()),
            ("window_handle", e.window_handle.is_some()),
            ("set_native_hooks", e.set_native_hooks.is_some()),
        ] {
            eprintln!("rvg_graphics_device_{suffix}={present}");
        }
        if let Some(caps) = e.abi_caps {
            // SAFETY: This loaded export takes no arguments and returns the v1 capability mask.
            eprintln!("abi_caps={:#x}", unsafe { caps() });
        }
        // SAFETY: The pinned library implements the process-final reims_vgpu.h signature.
        let finish: unsafe extern "C" fn(u64) -> bool =
            unsafe { lib.symbol("rvg_quiesce_for_exit") }.unwrap();
        let result = std::panic::catch_unwind(|| {
            let check_features = |features: ProbeFeatures| {
                if require_vt_messages {
                    assert_ne!(
                        features.lo & SURFACE_PAGES_LO,
                        0,
                        "hardware decode probe requires SURFACE_PAGES"
                    );
                    assert_ne!(
                        features.hi & VT_MESSAGES_HI,
                        0,
                        "hardware decode probe requires VT_MESSAGES"
                    );
                }
            };
            // Warm up on the actual ARM64 path first. Compare like-for-like process deltas
            // after warmup, since the DLL and the GPU driver keep process-scoped state.
            check_features(probe(&lib, import_guest_ram));
            let start = handles();
            eprintln!("closed warmup handles={start}");
            for cycle in 1..=2 {
                check_features(probe(&lib, import_guest_ram));
                eprintln!("closed cycle={cycle} handles={}", handles());
            }
            let mid = handles();
            for cycle in 1..=2 {
                direct_cycle(&api);
                eprintln!("direct create/release cycle={cycle} handles={}", handles());
            }
            let vm = mid.saturating_sub(start);
            let direct = handles().saturating_sub(mid);
            eprintln!(
                "post-warmup handle growth (import_guest_ram={import_guest_ram}): vmapple={vm} direct={direct}"
            );
            // Each imported VM pins 1 process-lifetime RAM section handle per reims_vgpu.h;
            // opt-out mode keeps anonymous RAM and pins 0 extra handles.
            let pinned_per_cycle: u32 = u32::from(import_guest_ram);
            assert!(
                vm <= direct + 2 * pinned_per_cycle,
                "more retained handles than the standalone DLL control plus pinned RAM sections"
            );
        });
        // SAFETY: All devices and MMIO owners are gone, even on unwind. Last DLL call in this binary.
        if !unsafe { finish(5000) } {
            eprintln!("rvg_quiesce_for_exit failed, bypassing CRT teardown");
            unsafe extern "C" {
                fn _exit(status: i32) -> !;
            }
            // SAFETY: The ABI forbids running CRT exit handlers with a live GPU.
            unsafe { _exit(1) }
        }
        eprintln!("rvg_quiesce_for_exit(5000)=true");
        if let Err(error) = result {
            std::panic::resume_unwind(error);
        }
    }

    #[test]
    #[ignore = "requires REIMS_ARM64_REAL_VGPU_DLL (basic ABI/display with RAM import on; run with --exact)"]
    fn real_release_dll() {
        run_real_dll_probe(true, false);
    }

    #[test]
    #[ignore = "requires REIMS_ARM64_REAL_VGPU_DLL (basic ABI/display with RAM import off; run with --exact)"]
    fn real_release_dll_ram_import_off() {
        run_real_dll_probe(false, false);
    }

    #[test]
    #[ignore = "requires REIMS_ARM64_REAL_VGPU_DLL on a host with hardware video decode (asserts VT_MESSAGES; run with --exact)"]
    fn real_release_dll_video_decode() {
        run_real_dll_probe(true, true);
    }
}
