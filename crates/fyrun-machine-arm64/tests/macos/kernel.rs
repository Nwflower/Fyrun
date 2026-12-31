//! Synthetic thin ARM64 images and guest-visible K2 handoff bytes.
#![deny(unsafe_code)]

use crate::common::{RAM_BASE, read_bytes, read_u32, read_u64};
use fyrun_machine_arm64::platform::{
    AdtNode, Arm64Machine, Arm64MachineConfig, XnuBootSpec, XnuImage,
};
use fyrun_types::{Gpa, GuestMemory};

const RAM: u64 = 64 << 20;
const VIRT: u64 = 0xffff_fe00_0600_0000;
const LOAD: u64 = RAM_BASE + (LINK - VIRT);
const ARGS: u64 = LOAD + 0xc000;
const ADT: u64 = ARGS + 0x4000;
const LINK: u64 = 0xffff_fe00_0700_4000;
const TEXT: u64 = LINK + 0x8000;
const OLD: u64 = 0xffff_ff80_0000_0000;
const MAIN: u32 = 0x8000_0028;
const EXEC: usize = 32;
const HEADER: usize = EXEC + 72;
const ENTRY: usize = HEADER + 72;

fn word(file: &mut [u8], at: usize, value: u32) {
    file[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn long(file: &mut [u8], at: usize, value: u64) {
    file[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

// Load commands deliberately list the higher segment first. The VA gap differs
// from the file gap, so treating entryoff as a VA displacement fails.
fn fileset(main: bool) -> Vec<u8> {
    let mut file = vec![0; 0x400c];
    for (at, value) in [
        (0, 0xfeed_facf),
        (4, 0x0100_000c),
        (12, 0xc),
        (16, 3),
        (20, 144 + if main { 24 } else { 288 }),
    ] {
        word(&mut file, at, value);
    }
    for (at, va, off, len, prot) in [(EXEC, TEXT, 0x4000, 12, 5), (HEADER, LINK, 0, 0x400, 1)] {
        word(&mut file, at, 0x19);
        word(&mut file, at + 4, 72);
        long(&mut file, at + 24, va);
        long(&mut file, at + 32, 0x4000);
        long(&mut file, at + 40, off);
        long(&mut file, at + 48, len);
        word(&mut file, at + 56, 7);
        word(&mut file, at + 60, prot);
    }
    file[EXEC + 8..EXEC + 19].copy_from_slice(b"__TEXT_EXEC");
    file[HEADER + 8..HEADER + 14].copy_from_slice(b"__TEXT");
    if main {
        word(&mut file, ENTRY, MAIN);
        word(&mut file, ENTRY + 4, 24);
        long(&mut file, ENTRY + 8, 0x4008);
    } else {
        word(&mut file, ENTRY, 5);
        word(&mut file, ENTRY + 4, 288);
        word(&mut file, ENTRY + 8, 6);
        word(&mut file, ENTRY + 12, 68);
        long(&mut file, ENTRY + 272, TEXT + 4);
    }
    word(&mut file, 0x4004, 0xd503_201f);
    word(&mut file, 0x4008, 0xd65f_03c0);
    file
}

fn zero_based_execute() -> Vec<u8> {
    let mut file = fileset(false);
    word(&mut file, 12, 2); // MH_EXECUTE
    word(&mut file, 16, 2);
    word(&mut file, 20, 72 + 288);
    file[EXEC + 14..EXEC + 24].fill(0); // __TEXT
    long(&mut file, EXEC + 24, 0);
    file.copy_within(ENTRY..ENTRY + 288, HEADER); // only __TEXT and LC_UNIXTHREAD
    long(&mut file, HEADER + 272, 4);
    file
}

fn spec(file: &[u8]) -> XnuBootSpec<'_> {
    XnuBootSpec {
        image: XnuImage::MachO(file),
        virt_base: OLD,
        adt_gpa: ADT,
        boot_args_gpa: ARGS,
        command_line: "-v",
        random_seed: [0x42; 64],
        ecid: 71,
        machine_type: 0x1234,
        boot_flags: 0x1234_5678_9abc_def0,
        video: Default::default(),
    }
}

fn tree(machine: &Arm64Machine) -> AdtNode {
    let len = read_u32(machine.memory(), ARGS + 104) as usize;
    AdtNode::decode(&read_bytes(machine.memory(), ADT, len)).unwrap()
}

fn pair(base: u64, len: u64) -> Vec<u8> {
    [base.to_le_bytes(), len.to_le_bytes()].concat()
}

#[test]
fn single_text_segment_at_zero_preserves_zero_virtual_base() {
    let mut m = Arm64Machine::new(Arm64MachineConfig::vmapple(RAM)).unwrap();
    let file = zero_based_execute();
    let mut boot = spec(&file);
    boot.virt_base = 0;
    let cpu = m.load_xnu_boot(&boot).unwrap();
    assert_eq!(cpu.pc, RAM_BASE + 4);
    assert_eq!(read_u32(m.memory(), cpu.pc), 0xd503_201f);
    assert_eq!(read_u64(m.memory(), ARGS + 8), 0);
    assert_eq!(read_u64(m.memory(), ARGS + 96), ADT - RAM_BASE);
}

#[test]
fn fileset_maps_lowest_segment_and_zeroes_only_bss() {
    let mut m = Arm64Machine::new(Arm64MachineConfig::vmapple(RAM)).unwrap();
    m.memory().write_gpa(Gpa(LOAD), &[0xa5; 0xc000]).unwrap();
    let file = fileset(false);
    let cpu = m.load_xnu_boot(&spec(&file)).unwrap();
    assert_eq!((cpu.pc, cpu.x[0]), (LOAD + 0x8004, ARGS));
    let mem = m.memory();
    assert_eq!(read_u64(mem, ARGS + 8), VIRT);
    assert_eq!(read_u64(mem, ARGS + 96), VIRT + (ADT - RAM_BASE));
    let image = read_bytes(mem, LOAD, 0xc000);
    assert_eq!(&image[..0x400], &file[..0x400]);
    assert_eq!(&image[0x8000..0x800c], &file[0x4000..]);
    assert!(image[0x400..0x4000].iter().all(|&b| b == 0));
    assert!(image[0x4000..0x8000].iter().all(|&b| b == 0xa5));
    assert!(image[0x800c..].iter().all(|&b| b == 0));
    let root = tree(&m);
    let map = root.child("chosen").unwrap().child("memory-map").unwrap();
    assert_eq!(map.property("Kernel").unwrap(), pair(LOAD, 0xc000));
}

#[test]
fn main_resolves_exact_file_offset_with_or_without_header_mapping() {
    let mut m = Arm64Machine::new(Arm64MachineConfig::vmapple(RAM)).unwrap();
    let mut file = fileset(true);
    let cpu = m.load_xnu_boot(&spec(&file)).unwrap();
    assert_eq!(cpu.pc, LOAD + 0x8008);
    assert_eq!(read_u32(m.memory(), cpu.pc), 0xd65f_03c0);
    word(&mut file, 12, 2);
    word(&mut file, HEADER + 60, 5);
    long(&mut file, ENTRY + 8, 0x300);
    let mut boot = spec(&file);
    boot.virt_base = LINK - 0x4000;
    let cpu = m.load_xnu_boot(&boot).unwrap();
    assert_eq!(cpu.pc, LOAD + 0x300);
    assert_eq!(read_u64(m.memory(), ARGS + 8), VIRT);
}

#[test]
fn boot_args_match_lp64_with_full_modern_command_line_and_reset() {
    let mut m = Arm64Machine::new(Arm64MachineConfig::vmapple(RAM)).unwrap();
    let file = fileset(true);
    let line = "x".repeat(1023);
    let mut boot = spec(&file);
    boot.command_line = &line;
    m.memory().write_gpa(Gpa(ARGS), &[0xa5; 1153]).unwrap();
    m.load_xnu_boot(&boot).unwrap();
    let root = tree(&m);
    let chosen = root.child("chosen").unwrap();
    assert_eq!(chosen.property("dram-size").unwrap(), RAM.to_le_bytes());
    assert_eq!(chosen.property("nvram-proxy-data").unwrap().len(), 8192);
    let map = chosen.child("memory-map").unwrap();
    assert_eq!(map.property("BootArgs").unwrap(), pair(ARGS, 1152));
    let len = root.encode().unwrap().len();
    assert_eq!(map.property("DeviceTree").unwrap(), pair(ADT, len as u64));
    let mut expected = vec![0; 1153];
    word(&mut expected, 0, 0x0002_0003);
    // One CPU, aligned stack guard and a page-rounded 640 x 1136 surface.
    let vram = RAM_BASE + RAM - 0x24000 - 0x2c8000;
    for (at, value) in [
        (8, VIRT),
        (16, RAM_BASE),
        (24, vram - RAM_BASE),
        (32, (ADT + len as u64).next_multiple_of(0x4000)),
        (40, vram),
        (48, 1),
        (56, 2560),
        (64, 640),
        (72, 1136),
        (80, 0x10020),
        (96, VIRT + (ADT - RAM_BASE)),
        (1136, boot.boot_flags),
        (1144, RAM),
    ] {
        long(&mut expected, at, value);
    }
    word(&mut expected, 88, boot.machine_type);
    word(&mut expected, 104, len as u32);
    expected[108..1131].copy_from_slice(line.as_bytes());
    expected[1152] = 0xa5;
    assert_eq!(read_bytes(m.memory(), ARGS, 1153), expected);
    m.memory().write_gpa(Gpa(ARGS), &[0; 1152]).unwrap();
    m.reset().unwrap();
    assert_eq!(read_bytes(m.memory(), ARGS, 1153), expected);
}

#[test]
fn adt_matches_board_devices_msi_target_and_cpu_affinity() {
    for apple in [false, true] {
        let cfg = if apple {
            Arm64MachineConfig::vmapple(RAM)
        } else {
            Arm64MachineConfig::new(RAM_BASE, RAM)
        };
        let mut m = Arm64Machine::new(cfg.with_vcpus(17)).unwrap();
        m.load_xnu_boot(&spec(&fileset(true))).unwrap();
        let root = tree(&m);
        let cpu = root.child("cpus").unwrap().child("cpu16").unwrap();
        assert_eq!(cpu.property("reg").unwrap(), 0x100u32.to_le_bytes());
        let hz = 24_000_000u32.to_le_bytes();
        let frequency = cpu.property("timebase-frequency").unwrap();
        if apple {
            assert_eq!(frequency, 24_000_000u64.to_le_bytes());
        } else {
            assert_eq!(frequency, hz);
        }
        let io = root.child("arm-io").unwrap();
        let reg = |name| io.child(name).unwrap().property("reg").unwrap();
        let chosen = root.child("chosen").unwrap();
        let (ecam, bell) = if apple {
            assert!(io.child("vmapple-aux").is_none());
            assert!(chosen.property("vmapple-aux").is_none());
            assert_eq!(
                io.child("timer")
                    .unwrap()
                    .property("clock-frequency")
                    .unwrap(),
                hz
            );
            assert_eq!(
                reg("gic"),
                [
                    pair(0, 0x10000),
                    pair(0x10000, 4 << 20),
                    pair(0x0fff_0000, 0x10000)
                ]
                .concat()
            );
            assert_eq!(
                reg("aes"),
                [pair(0x2022_0000, 0x4000), pair(0x2023_0000, 0x4000)].concat()
            );
            assert_eq!(
                root.child("vmapple-cfg").unwrap().property("reg").unwrap(),
                pair(0x0040_0000, 0x10000)
            );
            for (name, base, size) in [
                ("uart0", 0x1001_0000, 0x10000),
                ("pl031-rtc", 0x1005_0000, 4096),
                ("pl061-buttons", 0x1006_0000, 4096),
                ("pvpanic", 0x1007_0000, 2),
                ("bdif", 0x2000_0000, 2 << 20),
                ("avp-rtc", 0x2024_0000, 4096),
            ] {
                assert_eq!(reg(name), pair(base, size), "{name}");
            }
            assert!(m.read_u8(0x2007_0001).is_ok());
            assert!(m.read_u8(0x2007_0002).is_err());
            (0x4000_0000, 0x1fff_0040u64)
        } else {
            assert!(io.child("gic-v2m").is_none());
            assert_eq!(reg("uart"), pair(0x0900_0000, 4096));
            assert_eq!(reg("vmapple-aux"), pair(0x0a00_0000, 0x30000));
            assert_eq!(chosen.property("vmapple-aux").unwrap(), reg("vmapple-aux"));
            (0x3f00_0000, 0x0809_0040u64)
        };
        assert_eq!(
            reg("pcie"),
            pair(if apple { 0x3000_0000 } else { ecam }, 0x1000_0000)
        );
        let pci = io.child("pcie").unwrap();
        assert_eq!(
            pci.property("mmio").unwrap(),
            pair(0x5000_0000, 0xb000_0000)
        );
        let gpu = pci.child("reims-vgpu").unwrap();
        assert_eq!(gpu.property("msi-doorbell").unwrap(), bell.to_le_bytes());
        let rid = u32::from_le_bytes(gpu.property("requester-id").unwrap().try_into().unwrap());
        assert_eq!(
            gpu.property("reg").unwrap(),
            pair(ecam + (u64::from(rid) << 12), 4096)
        );
    }
}

#[test]
fn malformed_images_and_invalid_placements_preserve_all_ram_and_prior_handoff() {
    let mut m = Arm64Machine::new(Arm64MachineConfig::vmapple(RAM)).unwrap();
    let file = fileset(true);
    let mut prior = spec(&file);
    prior.virt_base = LINK - 0x40000;
    prior.boot_args_gpa += 0x4000;
    prior.adt_gpa += 0x4000;
    let original = m.load_xnu_boot(&prior).unwrap();
    // Dirty every candidate destination, including BSS. Detect any early write.
    let before = vec![0x55; RAM as usize];
    m.memory().write_gpa(Gpa(RAM_BASE), &before).unwrap();
    let mut after = vec![0; before.len()];
    let mut reject = |case: &str, boot: XnuBootSpec<'_>| {
        assert!(m.load_xnu_boot(&boot).is_err(), "accepted {case}");
        m.memory().read_gpa(Gpa(RAM_BASE), &mut after).unwrap();
        assert!(after == before, "changed RAM for {case}");
        let cpu = m.initial_cpu_state();
        assert_eq!((cpu.pc, cpu.x[0]), (original.pc, original.x[0]), "{case}");
    };
    for (case, at, value) in [
        ("outside RAM", EXEC + 24, LINK + RAM),
        ("non-page-aligned vmaddr", EXEC + 24, TEXT + 4),
        ("overlap in memory", HEADER + 32, 0x8001),
        ("file alias", EXEC + 40, 0x300),
        ("past EOF", EXEC + 40, 0x4001),
        ("file overflow", EXEC + 40, u64::MAX - 8),
        ("VA overflow", EXEC + 24, u64::MAX - 0x3fff),
        ("size overflow", HEADER + 32, u64::MAX),
        ("filesize > vmsize", EXEC + 32, 8),
        ("non-executable", ENTRY + 8, 0x200),
        ("unmapped", ENTRY + 8, 0x3000),
        ("BSS", ENTRY + 8, 0x400c),
        ("bad alignment", ENTRY + 8, 0x4001),
        ("incomplete instruction", EXEC + 48, 11),
        ("entry overflow", ENTRY + 8, u64::MAX),
    ] {
        let mut bad = file.clone();
        long(&mut bad, at, value);
        reject(case, spec(&bad));
    }
    let mut bad = fileset(false);
    long(&mut bad, ENTRY + 272, TEXT + 12);
    reject("thread PC in BSS", spec(&bad));
    let mut duplicate = fileset(false);
    word(&mut duplicate, 16, 4);
    word(&mut duplicate, 20, 144 + 288 + 24);
    duplicate[ENTRY + 288..ENTRY + 312].copy_from_slice(&file[ENTRY..ENTRY + 24]);
    reject("thread and main", spec(&duplicate));
    let mut duplicate = file.clone();
    word(&mut duplicate, 16, 4);
    word(&mut duplicate, 20, 144 + 24 + 24);
    duplicate.copy_within(ENTRY..ENTRY + 24, ENTRY + 24);
    reject("duplicate LC_MAIN", spec(&duplicate));
    let mut guard = zero_based_execute();
    guard[EXEC + 8..EXEC + 18].copy_from_slice(b"__PAGEZERO");
    long(&mut guard, EXEC + 48, 0);
    word(&mut guard, EXEC + 60, 0);
    let mut boot = spec(&guard);
    boot.virt_base = 0;
    reject("only __PAGEZERO", boot);
    let mut bad = file.clone();
    word(&mut bad, 20, u32::MAX);
    reject("32-bit command extent", spec(&bad));
    let good = spec(&file);
    let line = "x".repeat(1024);
    for (name, boot) in [
        (
            "command line",
            XnuBootSpec {
                command_line: &line,
                ..good
            },
        ),
        (
            "ADT and kernel gap",
            XnuBootSpec {
                adt_gpa: LOAD + 0x4000,
                ..good
            },
        ),
        (
            "ADT and args",
            XnuBootSpec {
                adt_gpa: ARGS,
                ..good
            },
        ),
        (
            "ADT at stack",
            XnuBootSpec {
                adt_gpa: RAM_BASE + RAM - 0x4000,
                ..good
            },
        ),
        (
            "args beyond RAM",
            XnuBootSpec {
                boot_args_gpa: RAM_BASE + RAM,
                ..good
            },
        ),
        (
            "args overflow",
            XnuBootSpec {
                boot_args_gpa: u64::MAX - 0x3fff,
                ..good
            },
        ),
    ] {
        reject(name, boot);
    }
}
