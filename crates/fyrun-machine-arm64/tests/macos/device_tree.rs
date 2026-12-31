//! Offline wire and HVC probes, without firmware.
#![deny(unsafe_code)]

use fyrun_arm64::{HvcOutcome, Platform};
use fyrun_machine_arm64::platform::psci::{
    PSCI_AFFINITY_INFO_64, PSCI_CPU_ON_64, PSCI_FEATURES, PSCI_VERSION, VMAPPLE_CPU_INITIALIZE,
    VMAPPLE_PAC_SET_B_KEYS,
};
use fyrun_machine_arm64::platform::{
    AdtNode, FDT_MAGIC, RAM_BASE, VmappleAdtConfig, build_vmapple_adt,
};
use fyrun_machine_arm64::{Arm64Machine, Arm64MachineConfig};

const _: () = assert!(VMAPPLE_PAC_SET_B_KEYS == 0xc100_0003);

fn prop<'a>(node: &'a AdtNode, key: &str) -> &'a [u8] {
    node.property(key)
        .unwrap_or_else(|| panic!("missing {key}"))
}

#[test]
fn wire_layout_and_padding_are_exact() {
    let tree = AdtNode {
        properties: vec![("x".into(), vec![0x10, 0x80, 0xff]), ("a".into(), vec![])],
        children: vec![AdtNode::new("abc")],
    };
    // Hand-placed fields. The second key is out of sort order on purpose.
    let mut expected = [0; 132];
    expected[0] = 2;
    expected[4] = 1;
    expected[8] = b'x';
    expected[40] = 3;
    expected[44..47].copy_from_slice(&[0x10, 0x80, 0xff]);
    expected[48] = b'a';
    expected[84] = 1;
    expected[92..96].copy_from_slice(b"name");
    expected[124] = 4;
    expected[128..].copy_from_slice(b"abc\0");
    assert_eq!(tree.encode().unwrap(), expected);
    assert_eq!(AdtNode::decode(&expected).unwrap(), tree);
    for len in 0..expected.len() {
        assert!(AdtNode::decode(&expected[..len]).is_err(), "prefix {len}");
    }
    for len in 0..=9 {
        let mut node = AdtNode::default();
        node.properties.push(("k".repeat(31), vec![0x55; len]));
        let bytes = node.encode().unwrap();
        assert_eq!(bytes.len(), 44 + len.next_multiple_of(4));
        assert!(bytes[44 + len..].iter().all(|&b| b == 0));
        assert_eq!(AdtNode::decode(&bytes).unwrap(), node);
    }
}

#[test]
fn malformed_keys_templates_lengths_and_extra_bytes_fail() {
    for name in ["", "x\0y", "é", &"z".repeat(32)] {
        let mut node = AdtNode::default();
        node.properties.push((name.into(), vec![]));
        assert!(node.encode().is_err());
    }
    let valid = AdtNode::new("a").encode().unwrap();
    let mut bytes = valid.clone();
    bytes[8..40].fill(b'x');
    assert!(AdtNode::decode(&bytes).is_err());
    for (index, value) in [(8, 0xff), (8, 0), (13, 1), (46, 1), (43, 0x80)] {
        let mut bytes = valid.clone();
        bytes[index] = value;
        assert!(AdtNode::decode(&bytes).is_err(), "offset {index}");
    }
    for offset in [0, 4, 40] {
        let mut bytes = valid.clone();
        bytes[offset..offset + 4].copy_from_slice(&0x7fff_ffffu32.to_le_bytes());
        assert!(AdtNode::decode(&bytes).is_err());
    }
    let mut bytes = valid;
    bytes.push(0);
    assert!(AdtNode::decode(&bytes).is_err());
}

#[test]
fn total_node_property_byte_and_depth_limits_apply_both_ways() {
    let mut tree = AdtNode::default();
    for _ in 1..64 {
        tree = AdtNode {
            children: vec![tree],
            ..Default::default()
        };
    }
    let wire = tree.encode().unwrap();
    assert_eq!(AdtNode::decode(&wire).unwrap(), tree);
    tree = AdtNode {
        children: vec![tree],
        ..Default::default()
    };
    assert!(tree.encode().is_err());
    let mut nested = vec![0, 0, 0, 0, 1, 0, 0, 0];
    nested.extend(wire);
    assert!(AdtNode::decode(&nested).is_err());

    let mut wide = AdtNode {
        children: vec![AdtNode::default(); 4095],
        ..Default::default()
    };
    let mut bytes = wide.encode().unwrap();
    wide.children[0].children.push(AdtNode::default());
    assert!(wide.encode().is_err());
    bytes[12] = 1;
    bytes.extend([0; 8]);
    assert!(AdtNode::decode(&bytes).is_err());

    let mut many = AdtNode {
        properties: vec![("a".into(), vec![]); 65536],
        children: vec![AdtNode::default()],
    };
    let mut bytes = many.encode().unwrap();
    many.children[0] = AdtNode::new("extra");
    assert!(many.encode().is_err());
    bytes.truncate(bytes.len() - 8);
    bytes.extend(many.children[0].encode().unwrap());
    assert!(AdtNode::decode(&bytes).is_err());

    let mut large = AdtNode::default();
    large
        .properties
        .push(("k".into(), vec![0; (16 << 20) - 44]));
    let mut bytes = large.encode().unwrap();
    bytes.extend([0; 4]);
    bytes[40..44].copy_from_slice(&((16u32 << 20) - 40).to_le_bytes());
    large.properties[0].1.push(0);
    assert!(large.encode().is_err());
    assert!(AdtNode::decode(&bytes).is_err());
}

#[test]
fn vmapple_tree_has_per_cpu_affinities_chosen_and_ram() {
    let mut cfg = VmappleAdtConfig::new(17, RAM_BASE, 6 << 30, 0x1234_5678_aabb_ccdd);
    cfg.timebase_hz = 19_200_000;
    let tree = build_vmapple_adt(&cfg).unwrap();
    let wire = tree.encode().unwrap();
    let root = AdtNode::decode(&wire).unwrap();
    assert_eq!(root, tree);
    assert_eq!(root.encode().unwrap(), wire);
    assert_eq!(prop(&root, "name"), b"device-tree\0");
    assert_eq!(
        prop(root.child("arm-io").unwrap(), "compatible"),
        b"arm-io,vmapple1\0"
    );
    let cpus = root.child("cpus").unwrap();
    assert_eq!(cpus.children.len(), 17);
    assert_eq!(prop(cpus.child("cpu0").unwrap(), "state"), b"running\0");
    let cpu = cpus.child("cpu16").unwrap();
    assert_eq!(prop(cpu, "state"), b"waiting\0");
    assert_eq!(prop(cpu, "cpu-id"), 16u32.to_le_bytes());
    assert_eq!(prop(cpu, "reg"), 0x100u32.to_le_bytes());
    assert_eq!(
        prop(cpu, "timebase-frequency"),
        u64::from(cfg.timebase_hz).to_le_bytes()
    );

    let chosen = root.child("chosen").unwrap();
    assert_eq!(prop(chosen, "osenvironment"), b"main\0");
    assert_eq!(prop(chosen, "unique-chip-id"), cfg.ecid.to_le_bytes());
    assert_eq!(prop(chosen, "dram-base"), cfg.ram_base.to_le_bytes());
    assert_eq!(prop(chosen, "dram-size"), cfg.ram_size.to_le_bytes());
    let ram = [cfg.ram_base.to_le_bytes(), cfg.ram_size.to_le_bytes()].concat();
    assert_eq!(prop(chosen.child("memory-map").unwrap(), "RAM"), ram);
    assert_eq!(prop(root.child("memory").unwrap(), "reg"), ram);
    let scfg = prop(chosen, "syscfg-v2-data");
    assert_eq!(scfg.len(), 24);
    assert_eq!(&scfg[..12], b"SCfg\x18\0\0\0\x18\0\0\0");
    assert_eq!(&scfg[12..], [0; 12]);
    assert_eq!(prop(chosen, "pram"), [0; 256]);
    for node in [chosen, chosen.child("asmb").unwrap()] {
        assert_eq!(prop(node, "lp-sip0"), [0; 8]);
        assert_eq!(prop(node, "lp-sip1"), [0; 4]);
    }
    for key in [
        "secure-boot",
        "system-trusted",
        "certificate-security-mode",
        "certificate-production-status",
        "effective-security-mode-ap",
        "effective-production-status-ap",
    ] {
        assert_eq!(prop(chosen, key), [0; 4]);
    }
}

#[test]
fn chosen_proxy_is_one_complete_checksummed_chrp_bank() {
    let tree = build_vmapple_adt(&VmappleAdtConfig::new(1, RAM_BASE, 1 << 30, 7)).unwrap();
    let chosen = tree.child("chosen").unwrap();
    assert_eq!(prop(chosen, "nvram-total-size"), 16384u32.to_le_bytes());
    assert_eq!(prop(chosen, "nvram-bank-size"), 8192u32.to_le_bytes());
    assert_eq!(prop(chosen, "nvram-bank-count"), 2u32.to_le_bytes());
    assert_eq!(prop(chosen, "nvram-current-bank"), [0; 4]);
    let bank = prop(chosen, "nvram-proxy-data");
    assert_eq!(bank.len(), 8192);
    // Independently generated with Python struct.pack and zlib.adler32(bank[20:]).
    let mut expected = vec![0; 8192];
    expected[..9].copy_from_slice(b"\x5a\x82\x02\0nvram");
    expected[16..20].copy_from_slice(&0xb23d_0b20u32.to_le_bytes());
    expected[32..42].copy_from_slice(b"\x70\x7d\x81\0common");
    expected[0x830..0x834].copy_from_slice(&[0x7f, 0x97, 0x7d, 1]);
    expected[0x834..0x840].fill(0x77);
    assert_eq!(bank, expected);
}

#[test]
fn builder_rejects_invalid_topology_and_memory() {
    for (count, base, size) in [
        (0, RAM_BASE, 0x4000),
        (65, RAM_BASE, 0x4000),
        (1, RAM_BASE, 0),
        (1, RAM_BASE, 1),
        (1, 0, 0x4000),
        (1, RAM_BASE + 1, 0x4000),
        (1, u64::MAX - 0x3fff, 0x4000),
    ] {
        assert!(build_vmapple_adt(&VmappleAdtConfig::new(count, base, size, 1)).is_err());
    }
    let mut cfg = VmappleAdtConfig::new(64, RAM_BASE, 1 << 30, 1);
    let max = build_vmapple_adt(&cfg).unwrap();
    assert_eq!(max.child("cpus").unwrap().children.len(), 64);
    cfg.timebase_hz = 0;
    assert!(build_vmapple_adt(&cfg).is_err());
}

fn check_hvc(platform: &mut impl Platform) {
    for id in 0xc0ff_ffff..=0xc100_0010u64 {
        let mut regs = std::array::from_fn(|index| 0xabcd_0000 + index as u64);
        regs[0] = id;
        let saved = regs;
        assert_eq!(platform.hvc(0, 0, &mut regs).unwrap(), HvcOutcome::Continue);
        assert_eq!(regs[0], if id == 0xc100_0000 { 0 } else { u64::MAX });
        assert_eq!(regs[1..], saved[1..]);
    }
    let mut regs = [0; 31];
    regs[0] = VMAPPLE_CPU_INITIALIZE;
    assert_eq!(platform.hvc(0, 1, &mut regs).unwrap(), HvcOutcome::Exit);
    assert_eq!(regs[0], 0xc100_0000);
    assert_eq!(platform.smc(0, 0, &mut regs).unwrap(), HvcOutcome::Continue);
    assert_eq!(regs[0], 0);
}

#[test]
fn machine_and_smp_dispatch_leave_psci_and_linux_fdt_intact() {
    let cfg = Arm64MachineConfig::new(RAM_BASE, 16 << 20).with_vcpus(2);
    let mut machine = Arm64Machine::new(cfg).unwrap();
    assert_eq!(&machine.fdt()[..4], &FDT_MAGIC.to_be_bytes());
    check_hvc(&mut machine);
    check_hvc(&mut machine.vcpu_platform(0).unwrap());
    assert!(machine.psci().is_online(0).unwrap());
    assert!(!machine.psci().is_online(1).unwrap());
    assert!(!machine.psci().system_off().unwrap());
    assert!(!machine.psci().system_reset().unwrap());

    for (id, arg, expected) in [
        (PSCI_VERSION, 0, 0x0001_0001),
        (PSCI_FEATURES, VMAPPLE_CPU_INITIALIZE, u64::MAX),
        (PSCI_FEATURES, PSCI_CPU_ON_64, 0),
        (PSCI_AFFINITY_INFO_64, 1, 1),
        (PSCI_CPU_ON_64, 1, 0),
        (VMAPPLE_PAC_SET_B_KEYS, 0x1234, u64::MAX),
        (PSCI_AFFINITY_INFO_64, 1, 0),
    ] {
        let mut regs = [0; 31];
        regs[0] = id;
        regs[1] = arg;
        if id == PSCI_CPU_ON_64 {
            regs[2] = RAM_BASE + 0x1000;
            regs[3] = 42;
        }
        assert_eq!(machine.hvc(0, 0, &mut regs).unwrap(), HvcOutcome::Continue);
        assert_eq!(regs[0], expected);
    }
    let start = machine.psci().take_secondary_start(1).unwrap().unwrap();
    assert_eq!((start.entry, start.context_id), (RAM_BASE + 0x1000, 42));
}
