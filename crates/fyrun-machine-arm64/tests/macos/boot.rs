//! 26B131 cold boot invariants, without proprietary guest bytes.
#![deny(unsafe_code)]
use crate::common::{Asm, RAM_BASE, hvc_system_off, read_bytes, read_u32, read_u64, write_words};
use fyrun_arm64::{ExitReason, HvcOutcome, PauthKeys, PauthPolicy, Platform};
use fyrun_machine_arm64::{
    Arm64Machine, Arm64MachineConfig, Arm64SmpRunner, SmpEngineKind,
    platform::{AdtNode, Arm64MachineBackends, XnuBootSpec, XnuImage},
};
use fyrun_types::{Gpa, GuestMemory, VmStateCodec};

const ECID: u64 = 0x1122_3344_5566_7788;
const INIT: u64 = 0xc100_0000;
const LINK: u64 = 0xffff_fe00_0700_4000;
const ENTRY: u64 = 0xffff_fe00_09ed_0480;
const PAGE: u64 = 16384;

fn apple(mib: u64, cpus: u16) -> Arm64Machine {
    let mut cfg = Arm64MachineConfig::vmapple(mib << 20).with_vcpus(cpus);
    cfg.exec_config.pauth_policy = PauthPolicy::FullQarma5;
    Arm64Machine::new_with_backends(
        cfg,
        Arm64MachineBackends {
            vmapple_ecid: ECID,
            ..Default::default()
        },
    )
    .unwrap()
}

fn call(
    m: &mut impl Platform,
    cpu: u16,
    keys: &mut PauthKeys,
    id: u64,
    a: u64,
    b: u64,
) -> [u64; 31] {
    let mut x = [0x55; 31];
    x[..3].copy_from_slice(&[INIT + id, a, b]);
    let before = x;
    assert_eq!(
        m.hvc_with_pauth(cpu, 0, &mut x, keys).unwrap(),
        HvcOutcome::Continue
    );
    assert_eq!(x[1], before[1]);
    let preserved = if id == 1 { 4 } else { 2 };
    assert_eq!(&x[preserved..], &before[preserved..]);
    x
}

#[test]
fn pac_hvc_is_per_cpu_and_defaults_are_stable() {
    let mut m = apple(8, 2);
    let mut ap = m.vcpu_platform(1).unwrap();
    let mut keys = PauthKeys::default();
    assert_eq!(call(&mut m, 0, &mut keys, 0, 0, 0)[0], 0);
    let initial = keys.clone();
    let mut all = [keys.ia, keys.ib, keys.da, keys.db, keys.ga];
    all.sort();
    assert!(all[0] != 0 && all.windows(2).all(|w| w[0] != w[1]));
    let defaults = call(&mut m, 0, &mut keys, 1, 0, 0);
    let (rop, jop) = (defaults[2], defaults[3]);
    assert_eq!(defaults[0], 0);
    assert!(rop != 0 && jop != 0);
    let mut other = PauthKeys::default();
    assert_eq!(call(&mut ap, 1, &mut other, 0, 0, 0)[0], 0);
    assert_eq!(other, initial);
    assert_eq!(call(&mut m, 0, &mut keys, 3, rop ^ (1 << 63), 0)[0], 0);
    assert_ne!(keys.ib, initial.ib);
    assert_ne!(keys.db, initial.db);
    assert_eq!(
        (keys.ia, keys.da, keys.ga),
        (initial.ia, initial.da, initial.ga)
    );
    let task = keys.clone();
    let user = jop ^ (1 << 60);
    assert_eq!(call(&mut m, 0, &mut keys, 4, user, 0)[0], 0);
    assert_eq!(keys, task);
    assert_eq!(call(&mut m, 0, &mut keys, 5, 1, user)[0], 0);
    assert_ne!(keys.ia, initial.ia);
    assert_ne!(keys.da, initial.da);
    assert_eq!((keys.ib, keys.db, keys.ga), (task.ib, task.db, task.ga));
    assert_eq!(call(&mut m, 0, &mut keys, 5, 0, jop)[0], 0);
    assert_eq!(keys, task);
    assert_eq!(call(&mut m, 0, &mut keys, 1, 0, 0), defaults);
    for id in [2, 6, 0xf0, 0xff] {
        assert_eq!(call(&mut m, 0, &mut keys, id, 7, 8)[0], u64::MAX);
        assert_eq!(keys, task);
    }
    assert_eq!(call(&mut m, 0, &mut keys, 3, rop, 0)[0], 0);
    assert_eq!(keys, initial);
    assert_eq!(other, initial);
    assert_eq!(call(&mut ap, 1, &mut other, 3, rop ^ (1 << 63), 0)[0], 0);
    assert_eq!(other, task);
    assert_eq!(call(&mut ap, 1, &mut other, 0, 0, 0)[0], 0);
    assert_eq!(other, initial);
}

#[test]
fn guest_hvc_installs_keys_used_by_full_qarma5() {
    for engine in [SmpEngineKind::Interpreter, SmpEngineKind::Jit] {
        let m = apple(8, 1);
        let mut a = Asm::new();
        a.mov_imm(0, INIT);
        a.hvc(0);
        a.cbnz(0, "fail", true);
        a.mov_imm(0, INIT + 3);
        a.mov_imm(1, 0xdead_beef_1234_5678);
        a.hvc(0);
        a.cbnz(0, "fail", true);
        for op in 0..4 {
            a.mov_imm(4, 0x1234_5678);
            a.emit(0xdac1_0024 | (op << 10)); // PAC{I,D}{A,B} X4,X1
            a.mov_reg(8 + op as u8, 4);
            a.emit(0xdac1_1024 | (op << 10)); // AUT{I,D}{A,B} X4,X1
            a.mov_reg(12 + op as u8, 4);
        }
        hvc_system_off(&mut a);
        a.label("fail");
        a.hvc(1);
        write_words(m.memory(), RAM_BASE, &a.finish());
        let mut cpu = m.initial_cpu_state();
        cpu.pc = RAM_BASE;
        cpu.sys.tcr_el1 = 25 | (16 << 16);
        cpu.sys.sctlr_el1 = (3 << 30) | (1 << 27) | (1 << 13);
        let out = Arm64SmpRunner::new(&m, engine).run(cpu, 128).unwrap();
        let exit = &out.vcpus[0];
        assert_eq!(exit.reason, ExitReason::SystemOff);
        assert!(
            exit.state.x[8..12]
                .iter()
                .all(|&signed| signed != 0x1234_5678)
        );
        assert_eq!(exit.state.x[12..16], [0x1234_5678; 4]);
        let mut expected = PauthKeys::default();
        let mut platform = m.vcpu_platform(0).unwrap();
        call(&mut platform, 0, &mut expected, 0, 0, 0);
        call(&mut platform, 0, &mut expected, 3, 0xdead_beef_1234_5678, 0);
        assert_eq!(exit.state.keys, expected);
    }
}

fn spec(image: XnuImage<'_>) -> XnuBootSpec<'_> {
    XnuBootSpec {
        image,
        virt_base: 0xffff_ff80_0000_0000,
        adt_gpa: 0,
        boot_args_gpa: 0,
        command_line: "serial=3 debug=0x14e -v",
        random_seed: [0x5a; 64],
        ecid: ECID,
        machine_type: 0,
        boot_flags: 0,
        video: Default::default(),
    }
}

// Two sparse, file-backed segments with the real link and entry addresses.
fn fileset() -> Vec<u8> {
    let mut b = vec![0; 0x1000];
    let mut word = |i: usize, v: u32| b[i..i + 4].copy_from_slice(&v.to_le_bytes());
    for (i, v) in [
        (0, 0xfeed_facf),
        (4, 0x0100_000c),
        (12, 12),
        (16, 3),
        (20, 432),
        (32, 25),
        (36, 72),
        (92, 1),
        (104, 25),
        (108, 72),
        (164, 5),
        (176, 5),
        (180, 288),
        (184, 6),
        (188, 68),
        (0xc80, 0xd503_201f),
    ] {
        word(i, v);
    }
    for (i, v) in [
        (56, LINK),
        (64, PAGE),
        (80, 0x800),
        (128, ENTRY - 0x480),
        (136, PAGE * 2),
        (144, 0x800),
        (152, 0x800),
        (448, ENTRY),
    ] {
        b[i..i + 8].copy_from_slice(&v.to_le_bytes());
    }
    b
}

#[test]
fn high_va_block_congruence_compact_handoff_and_coverage() {
    let file = fileset();
    let boot = spec(XnuImage::MachO(&file));
    let mut m = apple(96, 2);
    let cpu = m.load_xnu_boot(&boot).unwrap();
    let mem = m.memory();
    assert_eq!(cpu.pc, 0x1_03ed_0480);
    assert_eq!(read_u32(mem, cpu.pc), 0xd503_201f);
    assert_eq!(read_u32(mem, 0x1_0100_4000), 0xfeed_facf);
    let args = cpu.x[0];
    assert_eq!(args, 0x1_03ed_8000);
    assert_eq!(read_u32(mem, args), 0x0002_0003);
    let virt = read_u64(mem, args + 8);
    assert_eq!(virt, 0xffff_fe00_0600_0000);
    assert_eq!((virt - RAM_BASE) & 0x1ff_ffff, 0);
    let adt = read_u64(mem, args + 96) - virt + RAM_BASE;
    assert_eq!(adt, args + PAGE);
    let len = read_u32(mem, args + 104);
    let top = read_u64(mem, args + 32);
    assert_eq!(top, (adt + u64::from(len)).next_multiple_of(PAGE));
    assert!(top <= RAM_BASE + (64 << 20));
    let vram = read_u64(mem, args + 40);
    assert_eq!(vram, RAM_BASE + read_u64(mem, args + 24));
    assert_eq!(vram + 0x2c8000, RAM_BASE + (96 << 20) - 0x34000);
    assert_eq!(read_u64(mem, args + 1144), 96 << 20);
    let tree = AdtNode::decode(&read_bytes(mem, adt, len as usize)).unwrap();
    let chosen = tree.child("chosen").unwrap();
    let seed = chosen.property("random-seed").unwrap();
    assert_eq!(seed.len(), 256);
    assert_eq!(&seed[..64], &boot.random_seed);
    assert_ne!(&seed[64..128], &seed[128..192]);
    assert_eq!(
        chosen.property("boot-args").unwrap(),
        b"serial=3 debug=0x14e -v\0"
    );
    let map = chosen.child("memory-map").unwrap();
    assert_eq!(map.property("kernel-only").unwrap(), b"true\0");
    assert_eq!(map.property("AAPL,phandle").unwrap(), 10u32.to_le_bytes());
    // At 64 MiB the high segment overlaps headless VRAM. At 80 MiB both
    // segments fit but subtracting VRAM and the image leaves only one block.
    assert!(
        apple(64, 1)
            .load_xnu_boot(&boot)
            .unwrap_err()
            .to_string()
            .contains("kernel outside RAM")
    );
    assert!(
        apple(80, 1)
            .load_xnu_boot(&boot)
            .unwrap_err()
            .to_string()
            .contains("bootstrap")
    );
}

#[test]
fn secondary_stacks_exclude_every_handoff_span_before_ram_writes() {
    let mut m = apple(8, 4);
    let data = 0xd503_201fu32.to_le_bytes();
    let raw = |load_gpa| XnuImage::Raw {
        data: &data,
        load_gpa,
        entry_gpa: load_gpa,
    };
    let mut boot = spec(raw(RAM_BASE));
    boot.virt_base = RAM_BASE;
    let valid = m.load_xnu_boot(&boot).unwrap();
    for id in 1..4 {
        let sp = RAM_BASE + (8 << 20) - 0x1000 - id * 0x10000;
        let page = sp & !(PAGE - 1);
        m.memory().write_gpa(Gpa(page), &[0xa5; 16]).unwrap();
        for bad in [
            XnuBootSpec {
                image: raw(page),
                ..boot
            },
            XnuBootSpec {
                boot_args_gpa: page,
                adt_gpa: RAM_BASE + PAGE,
                ..boot
            },
            XnuBootSpec {
                adt_gpa: page,
                boot_args_gpa: RAM_BASE + PAGE,
                ..boot
            },
        ] {
            assert!(m.load_xnu_boot(&bad).is_err());
            assert_eq!(read_bytes(m.memory(), page, 16), [0xa5; 16]);
            assert_eq!(m.initial_cpu_state().x[0], valid.x[0]);
        }
    }
}

#[test]
fn pe_serial_and_pe_identify_machine_follow_phandles_and_soc_ranges() {
    let mut m = apple(8, 2);
    let mut boot = spec(XnuImage::Raw {
        data: &[0; 4],
        load_gpa: RAM_BASE,
        entry_gpa: RAM_BASE,
    });
    boot.virt_base = RAM_BASE;
    let args = m.load_xnu_boot(&boot).unwrap().x[0];
    let tree = AdtNode::decode(&read_bytes(
        m.memory(),
        read_u64(m.memory(), args + 96),
        read_u32(m.memory(), args + 104) as usize,
    ))
    .unwrap();
    let io = tree.child("arm-io").unwrap();
    let handle = |node: &AdtNode, prop: &str| {
        u32::from_le_bytes(node.property(prop).unwrap().try_into().unwrap())
    };
    assert_eq!(handle(io, "AAPL,phandle"), 0x36);
    assert_eq!(io.property("soc-generation").unwrap(), b"VMApple2\0");
    let serial = handle(tree.child("defaults").unwrap(), "serial-device");
    assert_eq!(serial, 0x38);
    let uart = io
        .children
        .iter()
        .find(|n| n.property("AAPL,phandle") == Some(&serial.to_le_bytes()[..]))
        .unwrap();
    assert_eq!(uart.property("name").unwrap(), b"uart0\0");
    assert_eq!(uart.property("compatible").unwrap(), b"arm,pl011\0");
    assert!(uart.property("interrupts").is_none() && uart.property("interrupt-parent").is_none());
    let ranges = io.property("ranges").unwrap();
    assert_eq!(
        ranges,
        [
            0u64,
            0x1000_0000,
            0x7000_0000,
            0x7000_0000,
            0x8000_0000,
            0x8000_0000
        ]
        .map(u64::to_le_bytes)
        .concat()
    );
    let base = u64::from_le_bytes(ranges[8..16].try_into().unwrap());
    let offset = u64::from_le_bytes(uart.property("reg").unwrap()[..8].try_into().unwrap());
    assert_eq!(base + offset, 0x2001_0000);
    m.write_u32(base + offset, b'V'.into()).unwrap();
    assert_eq!(m.uart().tx_bytes().unwrap(), b"V");
    let gic = io.child("gic").unwrap();
    assert_eq!(
        gic.property("compatible").unwrap(),
        b"gic,vmapple1\0ARM,gicv3\0"
    );
    assert_eq!(gic.property("interrupt-controller").unwrap(), b"master\0");
    assert_eq!(handle(gic, "#interrupt-cells"), 2);
    assert_eq!(handle(gic, "#address-cells"), 0);
    assert_eq!(handle(gic, "AAPL,phandle"), 0x39);
    let mut pci = 0x0200_0000u32.to_le_bytes().to_vec();
    pci.extend(
        [0x5000_0000u64, 0x4000_0000, 0xb000_0000]
            .map(u64::to_le_bytes)
            .concat(),
    );
    assert_eq!(io.child("pcie").unwrap().property("ranges").unwrap(), pci);
    for (i, cpu) in tree.child("cpus").unwrap().children.iter().enumerate() {
        assert_eq!(handle(cpu, "AAPL,phandle"), 0x13 + i as u32);
        assert_eq!(handle(cpu, "interrupt-parent"), 0x39);
        assert_eq!(
            cpu.property("interrupts").unwrap(),
            [1u32, 1, 23, 1, 1, 1].map(u32::to_le_bytes).concat()
        );
        assert_eq!(
            cpu.property("state").unwrap(),
            if i == 0 { b"running\0" } else { b"waiting\0" }
        );
        for key in [
            "timebase-frequency",
            "clock-frequency",
            "bus-frequency",
            "memory-frequency",
            "peripheral-frequency",
            "fixed-frequency",
        ] {
            assert_eq!(cpu.property(key).unwrap(), 24_000_000u64.to_le_bytes());
        }
    }
}

#[test]
fn pac_snapshot_preserves_diversifiers_and_rejects_partial_state() {
    let mut m = apple(8, 2);
    let mut keys = PauthKeys::default();
    call(&mut m, 1, &mut keys, 0, 0, 0);
    let save = |m: &Arm64Machine| {
        let mut bytes = Vec::new();
        m.psci().save_to(&mut bytes).unwrap();
        bytes
    };
    let initial = save(&m);
    call(&mut m, 1, &mut keys, 4, 0x1234, 0);
    let changed = save(&m);
    // v3 appends ECID once, then ROP, EL0 JOP and EL1 JOP in vCPU order.
    let defaults = call(&mut m, 0, &mut keys, 1, 0, 0);
    let (rop, jop) = (defaults[2], defaults[3]);
    let expected = [ECID, rop, jop, jop, rop, 0x1234, jop].map(u64::to_le_bytes);
    assert_eq!(&changed[2 + 2 + 2 * 17 + 4..], expected.as_flattened());
    assert_ne!(initial, changed);
    let psci = m.psci();
    assert_eq!(psci.state_version(), 3);
    for mut bad in [
        &initial[..initial.len() - 1],
        &[initial.as_slice(), &[0]].concat(),
    ] {
        assert!(psci.load_from(3, &mut bad).is_err());
        assert_eq!(save(&m), changed);
    }
    psci.load_from(3, &mut initial.as_slice()).unwrap();
    assert_eq!(save(&m), initial);
    psci.load_from(3, &mut changed.as_slice()).unwrap();
    assert_eq!(save(&m), changed);
    let mut legacy = &initial[..initial.len() - 8 - 2 * 24];
    psci.load_from(2, &mut legacy).unwrap();
    assert_eq!(save(&m), initial);
}

#[test]
fn zero_bootstrap_blocks_rejected_even_when_segments_fit() {
    let mut data = fileset();
    let text = LINK + PAGE;
    data[128..136].copy_from_slice(&text.to_le_bytes());
    data[448..456].copy_from_slice(&text.to_le_bytes());
    let boot = spec(XnuImage::MachO(&data));
    let mut m = apple(32, 1);
    let err = m.load_xnu_boot(&boot).unwrap_err();
    assert!(err.to_string().contains("bootstrap"));
    assert_eq!(read_u32(m.memory(), 0x1_0100_4000), 0);
    assert!(apple(64, 1).load_xnu_boot(&boot).is_ok());
}

#[test]
fn direct_boot_uses_handoff_ecid_for_new_pac_state() {
    let mut m = apple(8, 1);
    let mut keys = PauthKeys::default();
    call(&mut m, 0, &mut keys, 0, 0, 0);
    let original = keys.clone();
    let mut boot = spec(XnuImage::Raw {
        data: &[0; 4],
        load_gpa: RAM_BASE,
        entry_gpa: RAM_BASE,
    });
    boot.virt_base = RAM_BASE;
    boot.ecid ^= 1;
    m.load_xnu_boot(&boot).unwrap();
    call(&mut m, 0, &mut keys, 0, 0, 0);
    assert_ne!(keys, original);
    boot.ecid = ECID;
    m.load_xnu_boot(&boot).unwrap();
    call(&mut m, 0, &mut keys, 0, 0, 0);
    assert_eq!(keys, original);
}
