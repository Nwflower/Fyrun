//! Raw little-endian properties from the 26B131 VMApple2 ADT.
#![deny(unsafe_code)]
use crate::common::{read_bytes, read_u32, read_u64};
use fyrun_machine_arm64::platform::{
    AdtNode, Arm64Machine, Arm64MachineConfig, BootVideo, RAM_BASE, VmappleAdtConfig, XnuBootSpec,
    XnuImage, build_vmapple_adt,
};

fn cells(node: &AdtNode, key: &str, words: &[u32]) {
    let expected: Vec<_> = words.iter().flat_map(|v| v.to_le_bytes()).collect();
    assert_eq!(node.property(key), Some(expected.as_slice()), "{key}");
}

#[test]
fn aes_and_pcie_match_board_interrupt_descriptors() {
    let cfg = VmappleAdtConfig::new(1, RAM_BASE, 4 << 30, 7);
    let bytes = build_vmapple_adt(&cfg).unwrap().encode().unwrap();
    let tree = AdtNode::decode(&bytes).unwrap();
    let io = tree.child("arm-io").unwrap();
    cells(io.child("gic").unwrap(), "AAPL,phandle", &[0x39]);
    let aes = io.child("aes").unwrap();
    assert_eq!(aes.property("device_type").unwrap(), b"aes\0");
    assert_eq!(aes.property("compatible").unwrap(), b"aes,s8000\0");
    cells(aes, "AAPL,phandle", &[0x37]);
    cells(aes, "interrupt-parent", &[0x39]);
    cells(aes, "interrupts", &[50, 1]);
    cells(aes, "clock-gates", &[0x30]);
    cells(aes, "aes-version", &[3]);
    cells(
        aes,
        "reg",
        &[0x2022_0000, 0, 0x4000, 0, 0x2023_0000, 0, 0x4000, 0],
    );
    let pci = io.child("pcie").unwrap();
    assert_eq!(pci.property("device_type").unwrap(), b"pci\0");
    assert_eq!(pci.property("compatible").unwrap(), b"pcie,vmapple1\0");
    cells(pci, "AAPL,phandle", &[0x3f]);
    cells(pci, "device-interrupt-parent", &[0x39]);
    cells(pci, "interrupt-base", &[64]);
    cells(pci, "bus-range", &[0, 8]);
    cells(pci, "dev-range", &[0, 255]);
    cells(pci, "#address-cells", &[3]);
    cells(pci, "#size-cells", &[2]);
    cells(pci, "msi-frame-index", &[2]);
    cells(pci, "reg", &[0x3000_0000, 0, 0x1000_0000, 0]);
    // Only the size differs: the 26B131 aperture cannot contain the 1 GiB BAR2.
    cells(
        pci,
        "ranges",
        &[0x0200_0000, 0x5000_0000, 0, 0x4000_0000, 0, 0xb000_0000, 0],
    );
}

#[test]
fn only_pl031_advertises_an_rtc_driver_match() {
    let cfg = VmappleAdtConfig::new(1, RAM_BASE, 4 << 30, 7);
    let bytes = build_vmapple_adt(&cfg).unwrap().encode().unwrap();
    let tree = AdtNode::decode(&bytes).unwrap();
    let io = tree.child("arm-io").unwrap();
    let rtc = io.child("pl031-rtc").unwrap();
    assert_eq!(rtc.property("compatible").unwrap(), b"ARM,pl031\0");
    cells(rtc, "AAPL,phandle", &[0x3d]);
    cells(rtc, "reg", &[0x1005_0000, 0, 0x1000, 0]);
    assert!(rtc.property("interrupts").is_none());
    assert!(
        io.child("avp-rtc")
            .unwrap()
            .property("compatible")
            .is_none()
    );
}

#[test]
fn linux_virt_keeps_its_pci_and_interrupt_map() {
    let map = Arm64MachineConfig::new(RAM_BASE, 4 << 30).address_map();
    assert_eq!((map.pl031, map.pl031_size), (0x0901_0000, 0x1000));
    assert_eq!(
        (map.pci_mmio, map.pci_mmio_size),
        (0x5000_0000, 0xb000_0000)
    );
    assert_eq!((map.pci_intx_base, map.pci_intx_count), (32, 128));
    assert!(map.gicv2m.is_none() && map.its.is_some());
}

#[test]
fn defaults_matches_26b131_wire_bytes() {
    let cfg = VmappleAdtConfig::new(1, RAM_BASE, 4 << 30, 7);
    let tree = build_vmapple_adt(&cfg).unwrap();
    let mut expected = vec![12, 0, 0, 0, 0, 0, 0, 0];
    let properties: [(&str, &[u8]); 12] = [
        ("AAPL,phandle", &[0x46, 0, 0, 0]),
        ("avp-encryption-version", &[0; 4]),
        ("kern.vm_compressor", &[4, 0, 0, 0]),
        ("ean-storage-present", &[]),
        ("serial-device", &[0x38, 0, 0, 0]),
        ("vmm-present", &[1, 0, 0, 0]),
        ("force-sep-nonce", &[1, 0, 0, 0]),
        ("pmap-max-asids", &[0, 0x40, 0, 0]),
        ("has-xart", &[1, 0, 0, 0]),
        ("no-effaceable-storage", &[]),
        ("sleep-disabled", &[1, 0, 0, 0]),
        ("name", b"defaults\0"),
    ];
    for (key, value) in properties {
        expected.extend_from_slice(key.as_bytes());
        expected.resize(expected.len() + 32 - key.len(), 0);
        expected.extend_from_slice(&(value.len() as u32).to_le_bytes());
        expected.extend_from_slice(value);
    }
    expected.extend_from_slice(&[0; 3]);
    assert_eq!(expected.len(), 488);
    assert_eq!(tree.child("defaults").unwrap().encode().unwrap(), expected);
}

fn installed_tree(cfg: Arm64MachineConfig) -> (AdtNode, u32) {
    let mut machine = Arm64Machine::new(cfg).unwrap();
    let spec = XnuBootSpec {
        image: XnuImage::Raw {
            data: &[0; 4],
            load_gpa: RAM_BASE + 0x80000,
            entry_gpa: RAM_BASE + 0x80000,
        },
        virt_base: RAM_BASE,
        adt_gpa: 0,
        boot_args_gpa: 0,
        command_line: "serial=3 debug=0x14e -v rd=md0",
        random_seed: [1; 64],
        ecid: 7,
        machine_type: 0,
        boot_flags: 7,
        video: BootVideo::default(),
    };
    let args = machine.load_xnu_boot(&spec).unwrap().x[0];
    let memory = machine.memory();
    let addr = read_u64(memory, args + 96);
    let len = read_u32(memory, args + 104);

    (
        AdtNode::decode(&read_bytes(memory, addr, len as usize)).unwrap(),
        len,
    )
}

#[test]
fn vmapple_exposes_psci_and_core_enable_markers() {
    let (tree, _) = installed_tree(Arm64MachineConfig::vmapple(16 << 20).with_vcpus(2));
    let pmgr = tree.child("pmgr").unwrap();
    assert_eq!(pmgr.properties.len(), 3);
    assert_eq!(pmgr.property("name").unwrap(), b"pmgr\0");
    assert_eq!(pmgr.property("compatible").unwrap(), b"ARM,psci\0");
    cells(pmgr, "AAPL,phandle", &[0x35]);
    let cpus = tree.child("cpus").unwrap();
    cells(cpus, "#address-cells", &[1]);
    cells(cpus, "#size-cells", &[0]);
    cells(cpus, "AAPL,phandle", &[0x12]);
    assert_eq!(cpus.children.len(), 2);
    for (id, state) in [(0, b"running\0"), (1, b"waiting\0")] {
        let cpu = cpus.child(&format!("cpu{id}")).unwrap();
        assert_eq!(cpu.property("state").unwrap(), state);
        cells(cpu, "cpu-id", &[id]);
        cells(cpu, "reg", &[id]);
        cells(cpu, "AAPL,phandle", &[0x13 + id]);
        cells(cpu, "interrupt-parent", &[0x39]);
        cells(cpu, "interrupts", &[1, 1, 23, 1, 1, 1]);
        if id == 0 {
            cells(cpu, "cpu-version", &[0]);
        } else {
            assert!(cpu.property("cpu-version").is_none());
        }
        cells(cpu, "function-enable_core", &[]);
    }
}

#[test]
fn linux_virt_xnu_handoff_omits_apple_power_properties() {
    let (tree, _) = installed_tree(Arm64MachineConfig::new(RAM_BASE, 16 << 20).with_vcpus(2));
    assert!(tree.child("pmgr").is_none());
    let cpus = tree.child("cpus").unwrap();
    for key in ["#address-cells", "#size-cells", "AAPL,phandle"] {
        assert!(cpus.property(key).is_none(), "{key}");
    }
    for name in ["cpu0", "cpu1"] {
        let cpu = cpus.child(name).unwrap();
        assert!(cpu.property("cpu-version").is_none());
        assert!(cpu.property("function-enable_core").is_none());
    }
}

#[test]
fn image4_template_is_vmapple_only_and_fits_one_raw_boot_page() {
    let (apple, len) = installed_tree(Arm64MachineConfig::vmapple(16 << 20));
    assert_eq!(apple.child("cpus").unwrap().children.len(), 1);
    eprintln!("single-CPU raw XNU ADT: {len} bytes");
    assert!(len <= 16 * 1024, "single-CPU ADT uses {len} bytes");
    let (linux, _) = installed_tree(Arm64MachineConfig::new(RAM_BASE, 16 << 20));
    let chosen = apple.child("chosen").unwrap();
    let other = linux.child("chosen").unwrap();
    let fields: [(&str, &[u8]); 6] = [
        ("boot-manifest-hash", &[0; 48]),
        ("sidp-rom-manifest-hash", &[0; 48]),
        ("gid-aes-key", &[0; 4]),
        ("uid-aes-key", &[0; 4]),
        ("boot-nonce", &[0; 8]),
        ("security-downgradable", &[1, 0, 0, 0]),
    ];
    for (key, bytes) in fields {
        assert_eq!(chosen.property(key), Some(bytes), "{key}");
        assert!(other.property(key).is_none(), "{key}");
    }
}
