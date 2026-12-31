//! PCI and C ABI integration, with optional live WHP and native GOP readback.
use crate::common::gpu_mock as mock;

use fyrun_devices::pc::Window;
use fyrun_gpu_reims::MockReimsGpuBackend;
use fyrun_host::HostLibrary;
use fyrun_hypervisor::MockHypervisorVm;
use fyrun_machine_x86::{
    Boot, Machine, NativeGpuOptions, NativeReimsGpuBackend, PlatformOptions, Topology, gpu_abi::*,
};
use fyrun_types::{
    BusAccessResult::Handled, DisplayMode, Gpa, GuestArch, ReimsGpuConfig, SharedPoolSlice,
};
use std::{
    io::Cursor,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering::SeqCst},
    },
};

const PCI: u64 = 0xe0020000;
const HIGH: u64 = 12 << 30;
static SERIAL: Mutex<()> = Mutex::new(());
fn write(m: &Machine, reg: u64, value: u32) {
    assert_eq!(
        m.bus().mmio_write(Gpa(PCI + reg), &value.to_le_bytes()),
        Handled,
        "reg {reg:x}"
    );
}
fn read(m: &Machine, addr: u64) -> u32 {
    let mut bytes = [0; 4];
    assert_eq!(m.bus().mmio_read(Gpa(addr), &mut bytes), Handled);
    u32::from_le_bytes(bytes)
}
fn machine() -> (Machine, ReimsGpuConfig) {
    let pool = SharedPoolSlice {
        gpa: Gpa(mock::BASE),
        length: 2 << 20,
    };
    // Exercise a split RAM section and nonzero file offset without allocating GiBs.
    let layout = fyrun_types::MemoryLayout {
        low_ram_limit: 2 << 20,
        ..fyrun_types::MemoryLayout::macos_q35()
    };
    let t = Topology::new(
        fyrun_core::MachineBlueprint::new(layout, 1).unwrap(),
        4 << 20,
        Some(pool),
    )
    .unwrap();
    let opts = PlatformOptions {
        option_rom: Some(vec![0x55, 0xaa, 1, 2]),
        mmio64: Some(Window {
            base: HIGH,
            size: 2 << 30,
        }),
        ..Default::default()
    };
    let m = Machine::with_platform(
        t,
        Arc::new(MockHypervisorVm::default()),
        Boot::Ovmf {
            code: &[0; 4096],
            vars: &[0; 4096],
        },
        opts,
    )
    .unwrap();
    let cfg = ReimsGpuConfig {
        guest_arch: GuestArch::X86_64,
        displays: vec![
            DisplayMode {
                width: 640,
                height: 480,
                refresh_hz: 60
            };
            2
        ],
        pool_base: pool.gpa,
        pool_size: pool.length,
        enable_dirty_scanout_watch: true,
        enable_route_doorbell: true,
    };
    (m, cfg)
}
#[test]
fn mmio64_rom_and_wide_doorbells_restore() {
    let _guard = SERIAL.lock().unwrap();
    let (mut m, cfg) = machine();
    m.attach_gpu(
        cfg,
        Default::default(),
        Box::new(|host| {
            Ok(Arc::new(MockReimsGpuBackend::new(
                host,
                false,
                (Gpa(mock::BASE), 2 << 20),
            )?))
        }),
    )
    .unwrap();
    assert_eq!(read(&m, PCI + 0x50) & 255, 0x10);
    write(&m, 0x30, !0x7ff);
    assert_eq!(read(&m, PCI + 0x30), 0xfffff000);
    write(&m, 0x30, 0xc0000001);
    write(&m, 0x1c, 3);
    write(&m, 0x20, 0x40000000);
    write(&m, 0x24, u32::MAX);
    assert_eq!(read(&m, PCI + 0x24), u32::MAX);
    write(&m, 0x24, 3);
    write(&m, 4, 6);
    assert_eq!(read(&m, 0xc0000000), 0x0201aa55);
    m.memory().write_gpa(Gpa(HIGH), &[7]).unwrap();
    let mut image = Cursor::new(vec![]);
    m.save(&mut image).unwrap();
    write(&m, 4, 0);
    write(&m, 0x30, 0);
    image.set_position(0);
    m.restore(&mut image).unwrap();
    assert_eq!(read(&m, 0xc0000000), 0x0201aa55);
    let mut byte = [0];
    m.memory().read_gpa(Gpa(HIGH), &mut byte).unwrap();
    assert_eq!(byte, [7]);
    m.close().unwrap();
}

static EVENTS: AtomicU32 = AtomicU32::new(0);
extern "C" fn create(cfg: *const RvgGraphicsDeviceConfig, out: *mut Handle) -> Status {
    // SAFETY: Test adapter lends one initialized configuration for this call.
    let c = unsafe { &*cfg };
    if c.memory_map.is_null() || c.memory_files.is_null() {
        return RVG_ERR_INVALID_ARGUMENT;
    }
    // SAFETY: C layout, matching non-null map and file arrays borrowed through create.
    let (map, file) = unsafe {
        (
            &*c.memory_map.cast::<RvgMemoryMap>(),
            &*c.memory_files.cast::<RvgMemoryRangeFile>(),
        )
    };
    if map.range_count != 2 || map.ranges.is_null() || file.offset != 0 || file.flags != 0 {
        return RVG_ERR_INVALID_ARGUMENT;
    }
    #[cfg(windows)]
    if file.handle.is_null() {
        return RVG_ERR_INVALID_ARGUMENT;
    }
    #[cfg(target_os = "linux")]
    if file.fd < 0 {
        return RVG_ERR_INVALID_ARGUMENT;
    }
    // SAFETY: The two ranges and matching file descriptors are borrowed through create.
    let (ram, high, second) = unsafe {
        (
            &*map.ranges,
            &*map.ranges.add(1),
            &*c.memory_files.cast::<RvgMemoryRangeFile>().add(1),
        )
    };
    if second.offset != 2 << 20
        || second.flags != 0
        || high.physical_address != 1 << 32
        || high.physical_length != 2 << 20
        || high.host_address.is_null()
        || ram.physical_address != 0
        || ram.physical_length != 2 << 20
        || ram.host_address.is_null()
    {
        return RVG_ERR_INVALID_ARGUMENT;
    }
    // SAFETY: The stopped VM owns the mapped guest RAM with no other writer.
    unsafe {
        fyrun_types::guest_mem_ops::guest_write_bytes(ram.host_address.cast(), &[0x59]);
        fyrun_types::guest_mem_ops::guest_write_bytes(high.host_address.cast(), &[0x60]);
    }
    // SAFETY: Forward identical borrowed arguments to the fixture.
    unsafe { (mock::api().create)(cfg, out) }
}
extern "C" fn frame(
    h: Handle,
    _: u32,
    n: *mut u64,
    f: *mut Handle,
    p: *mut *mut u8,
    w: *mut u32,
    y: *mut u32,
) -> Status {
    static BGRA: [u8; 4] = [10, 20, 30, 255];
    // SAFETY: All output slots are separate writable values, static pixels outlive the frame.
    unsafe {
        n.write(42);
        f.write(h);
        p.write(BGRA.as_ptr().cast_mut());
        w.write(1);
        y.write(1);
    }
    RVG_OK
}
extern "C" fn release_frame(_: Handle) {
    EVENTS.fetch_or(1, SeqCst);
}
extern "C" fn connected(_: Handle, display: u32, on: u32) -> Status {
    if (display, on) != (1, 1) {
        return RVG_ERR_INVALID_ARGUMENT;
    }
    EVENTS.fetch_or(2, SeqCst);
    RVG_OK
}
extern "C" fn resumed(_: Handle) {
    EVENTS.fetch_or(4, SeqCst);
}
extern "C" fn release(h: Handle) {
    // SAFETY: Sole matching handle allocated by mock create.
    unsafe { (mock::api().release)(h) }
    EVENTS.fetch_or(8, SeqCst);
}
extern "C" fn finish(timeout: u64) -> bool {
    timeout == 500 && EVENTS.fetch_or(16, SeqCst) == 15
}
#[test]
fn native_imports_ram_and_reads_frame_before_final_exit() {
    let _guard = SERIAL.lock().unwrap();
    let (mut m, cfg) = machine();
    #[cfg(windows)]
    let lib = Arc::new(HostLibrary::open("kernel32.dll").unwrap());
    #[cfg(target_os = "linux")]
    let lib = Arc::new(HostLibrary::open("libc.so.6").unwrap());
    let trace = mock::Trace::new(&lib);
    let ext = RvgExtensions {
        quiesce_for_exit: Some(finish),
        display_frame_at: Some(frame),
        display_frame_release: Some(release_frame),
        set_display_connected: Some(connected),
        resumed: Some(resumed),
    };
    let api = RvgVtable {
        create,
        release,
        ..mock::api()
    };
    m.attach_gpu(
        cfg.clone(),
        Default::default(),
        Box::new(move |host| {
            let opts = NativeGpuOptions {
                connected_displays: 1,
                loads_snapshot: true,
            };
            // SAFETY: All entries are static fixture functions using the same live mock handle.
            Ok(Arc::new(unsafe {
                NativeReimsGpuBackend::from_vtable_with_extensions(
                    api,
                    ext,
                    Some(lib),
                    host,
                    &cfg,
                    opts,
                )
            }?))
        }),
    )
    .unwrap();
    let mut byte = [0];
    m.memory().read_gpa(Gpa(0), &mut byte).unwrap();
    assert_eq!(byte, [0x59]);
    m.memory().read_gpa(Gpa(1 << 32), &mut byte).unwrap();
    assert_eq!(byte, [0x60]);
    let display = m.gpu_display(0).unwrap();
    assert_eq!(display.frame_count, 42);
    assert_eq!(*display.rgba, [30, 20, 10, 255]);
    m.set_gpu_display_connected(1, true).unwrap();
    let mut image = Cursor::new(vec![]);
    m.save(&mut image).unwrap();
    image.set_position(0);
    m.restore(&mut image).unwrap();
    assert_eq!(EVENTS.load(SeqCst), 3);
    m.resume().unwrap();
    m.join().unwrap();
    assert!(m.close_for_exit(500).unwrap());
    assert!(trace.released.load(SeqCst));
    assert_eq!(trace.interrupts.load(SeqCst), 0);
    assert_eq!(trace.route.load(SeqCst), 0);
    assert_eq!(trace.dirty.load(SeqCst), 0);
    assert_eq!(trace.pool.len(), 65536);
    assert_eq!(EVENTS.load(SeqCst), 31);
}

/// Optional host fixture. Run separately so final process quiescence cannot
/// affect another test using the native library.
#[cfg(all(windows, target_arch = "x86_64"))]
#[test]
fn whp_ovmf_gop_with_native_fixture() {
    use fyrun_devices::pc::smbios::{AppleModel, AppleProfile};
    use fyrun_machine_x86::{X86GuestProfile, native_gpu_factory};
    use std::{
        fs,
        path::PathBuf,
        time::{Duration, Instant},
    };
    let Some(dll) = std::env::var_os("REIMS_TEST_NATIVE_GPU") else {
        eprintln!(
            "Native fixture disabled, set REIMS_TEST_NATIVE_GPU, REIMS_TEST_GOP_ROM and REIMS_TEST_OVMF"
        );
        return;
    };
    let _guard = SERIAL.lock().unwrap();
    let dir = PathBuf::from(std::env::var_os("REIMS_TEST_OVMF").unwrap());
    let code = fs::read(dir.join("OVMF_CODE.fd")).unwrap();
    let vars = fs::read(dir.join("OVMF_VARS_clean.fd")).unwrap();
    let rom = fs::read(std::env::var_os("REIMS_TEST_GOP_ROM").unwrap()).unwrap();
    let cfg = fyrun_types::VmConfig {
        arch: GuestArch::X86_64,
        vcpu_count: 1,
        enable_x2apic: false,
        intercept_msr_gp: false,
        cpuid_policy: vec![],
    };
    let t = Topology::new(
        X86GuestProfile::MacOsQ35.blueprint(1).unwrap(),
        512 << 20,
        None,
    )
    .unwrap()
    .with_pool_size(512 << 20)
    .unwrap();
    let pool = t.pool().unwrap();
    let mut m = Machine::whp_with_platform(
        t,
        cfg,
        Boot::Ovmf {
            code: &code,
            vars: &vars,
        },
        PlatformOptions {
            apple_profile: Some(AppleProfile::new(AppleModel::MacPro7_1, 17)),
            option_rom: Some(rom),
            mmio64: Some(Window {
                base: 5 << 30,
                size: (1 << 46) - (5 << 30),
            }),
            ..Default::default()
        },
    )
    .unwrap();
    let opencore = std::env::var_os("REIMS_TEST_OPENCORE_RAW");
    if let Some(path) = &opencore {
        let disk = fyrun_storage::RawImageBackend::open_read_only(path, 512).unwrap();
        m.attach_virtio_blk(Arc::new(disk), *b"OpenCore-ReadOnly-01")
            .unwrap();
    }
    let gpu = ReimsGpuConfig {
        guest_arch: GuestArch::X86_64,
        displays: vec![DisplayMode {
            width: 1024,
            height: 768,
            refresh_hz: 60,
        }],
        pool_base: pool.gpa,
        pool_size: pool.length,
        enable_dirty_scanout_watch: true,
        enable_route_doorbell: false,
    };
    let lib = Arc::new(HostLibrary::open(dll).unwrap());
    // SAFETY: Opt-in fixture points to the trusted reims_vgpu.h implementation.
    let factory = unsafe { native_gpu_factory(lib, gpu.clone(), NativeGpuOptions::default()) };
    m.attach_gpu(gpu, Default::default(), factory).unwrap();
    let actual = m.native_gpu_pool_range();
    let console = m.take_com1().unwrap();
    let mut log = vec![];
    m.resume().unwrap();
    let start = Instant::now();
    while !m.is_stopped() && start.elapsed() < Duration::from_secs(25) {
        std::thread::sleep(Duration::from_millis(50));
        log.extend(console.try_iter());
        let output = String::from_utf8_lossy(&log);
        if output.contains("Shell>")
            || output.contains("Halting on critical error")
            || output.contains("Press any key to enter")
        {
            break;
        }
    }
    let stop = m.pause();
    let frame = m.gpu_display(0);
    let bar_hi = read(&m, PCI + 0x1c);
    let bar_lo = read(&m, PCI + 0x18);
    eprintln!(
        "OVMF BAR2 {bar_hi:x}:{bar_lo:08x}, pool={actual:?}, serial {}",
        String::from_utf8_lossy(&log)
    );
    let released = m.close_for_exit(5000).unwrap();
    assert!(released, "native GPU remains live at process exit");
    assert_eq!(stop.unwrap(), fyrun_types::VcpuRunControl::Stop);
    assert!(actual.is_some_and(|p| p.gpa == pool.gpa && p.length <= pool.length));
    let frame = frame.unwrap();
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.debug/q35-macos-gop.png");
    fs::write(path, frame.encode_png().unwrap()).unwrap();
    let visible = frame
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| p[..3] != [0, 0, 0])
        .count();
    eprintln!(
        "Native frame {}x{}, {visible} non-black pixels",
        frame.width, frame.height
    );
    assert!(visible > 0);
    assert_ne!(bar_hi, 0);
    if opencore.is_some() {
        let output = String::from_utf8_lossy(&log);
        assert!(output.contains("BdsDxe: starting"), "{output}");
        // Once GOP works OpenCore prints to the screen, bypassing COM1.
        // This fixture deliberately has no OS volume. Check the first two
        // lines by their repeated 8x16 glyphs, independent of RGB intensity.
        assert_oc_console(&frame);
        assert!(!output.contains("Missing compatible GOP"), "{output}");
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn assert_oc_console(frame: &fyrun_devices::virtio::GpuDisplay) {
    let mut glyphs = std::collections::BTreeMap::new();
    glyphs.insert(b' ', 0u128);
    for (row, line) in [
        "OCB: System has no boot entries",
        "OC: Failed to show boot menu!",
    ]
    .iter()
    .enumerate()
    {
        for (col, ch) in line.bytes().enumerate() {
            let mut glyph = 0u128;
            for bit in 0..128 {
                let i = 4 * ((16 * row + bit / 8) * frame.width as usize + col * 8 + bit % 8);
                if frame.rgba[i..i + 3] != [0, 0, 0] {
                    glyph |= 1 << bit;
                }
            }
            if let Some(previous) = glyphs.insert(ch, glyph) {
                assert_eq!(previous, glyph, "inconsistent glyph at {row},{col}");
            }
        }
    }
    let distinct: std::collections::BTreeSet<_> = glyphs.values().collect();
    assert_eq!(
        distinct.len(),
        glyphs.len(),
        "OpenCore console text mismatch"
    );
}
