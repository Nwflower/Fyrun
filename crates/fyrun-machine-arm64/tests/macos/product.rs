//! 26B131 product identity and RAM-backed console, without guest assets.
#![deny(unsafe_code)]
use crate::common::{RAM_BASE, read_bytes, read_u32, read_u64};
use fyrun_machine_arm64::platform::{
    AdtNode, Arm64Machine, Arm64MachineConfig, BootVideo, VmappleAdtConfig, XnuBootSpec, XnuImage,
    build_vmapple_adt,
};
use fyrun_types::{Gpa, GuestMemory};

const ECID: u64 = 0x1122_3344_5566_7788;
const RAM: u64 = 16 << 20;
const PAGE: u64 = 0x4000;

fn boot() -> XnuBootSpec<'static> {
    XnuBootSpec {
        image: XnuImage::Raw {
            data: &[0; 4],
            load_gpa: RAM_BASE + 0x80000,
            entry_gpa: RAM_BASE + 0x80000,
        },
        virt_base: RAM_BASE,
        adt_gpa: 0,
        boot_args_gpa: 0,
        command_line: "",
        random_seed: [1; 64],
        ecid: ECID,
        machine_type: 0,
        boot_flags: 7,
        video: BootVideo::default(),
    }
}

fn tree(m: &Arm64Machine, args: u64) -> AdtNode {
    let mem = m.memory();
    let addr = read_u64(mem, args + 96);
    let len = read_u32(mem, args + 104);
    AdtNode::decode(&read_bytes(mem, addr, len as usize)).unwrap()
}

fn word(node: &AdtNode, key: &str) -> u32 {
    u32::from_le_bytes(node.property(key).unwrap().try_into().unwrap())
}

fn check_product(root: &AdtNode) {
    assert_eq!(root.property("model").unwrap(), b"VirtualMac2,1\0");
    assert_eq!(
        root.property("compatible").unwrap(),
        b"VMA2MACOSAP\0VirtualMac2,1\0AppleVirtualPlatformARM\0"
    );
    let product = root.child("product").unwrap();
    assert_eq!(product.properties.len(), 44);
    for (key, value) in [
        ("AAPL,phandle", 0x47),
        ("single-stage-boot", 1),
        ("dual-iboot-support", 1),
        ("has-virtualization", 1),
        ("artwork-scale-factor", 2),
        ("udid-version", 2),
    ] {
        assert_eq!(word(product, key), value, "{key}");
    }
    for (key, value) in [
        ("product-name", "Apple Virtual Machine 1"),
        (
            "product-description",
            "virtual machine for ARM-v8.4 with Apple Silicon extensions",
        ),
        ("unique-model", "VMA2MACOSAP"),
        ("sub-product-type", "VirtualMac2,1"),
        ("fdr-product-type", "VirtualMac2,1"),
        ("graphics-featureset-class", "APPLE7"),
        (
            "graphics-featureset-fallbacks",
            "APPLE6:APPLE5:APPLE4:APPLE3:APPLE3v1:APPLE2:APPLE1:GLES2,0",
        ),
        ("partition-style", "macOS"),
        ("artwork-device-idiom", "mac"),
    ] {
        assert_eq!(
            product.property(key).unwrap(),
            format!("{value}\0").as_bytes(),
            "{key}"
        );
    }
    assert_eq!(
        product.property("product-id").unwrap(),
        [
            0xc07bf123u32,
            0xb8eac60d,
            0x03142e16,
            0xe091ea3b,
            0x1015f657
        ]
        .map(u32::to_le_bytes)
        .concat()
    );
    let util = product.child("util").unwrap();
    assert_eq!(util.properties.len(), 6);
    assert_eq!(word(util, "AAPL,phandle"), 0x49);
    assert_eq!(word(util, "low-level-fw-device-info"), 1);
    assert_eq!(util.property("reg"), Some([].as_slice()));
    assert_eq!(
        util.property("regions").unwrap(),
        [
            1u32, 0, 10485760, 2, 10485760, 1048576, 3, 11534336, 5242880, 7, 16777216, 4096, 4,
            16781312, 5238784, 5, 22020096, 5242880, 6, 27262976, 6291456,
        ]
        .map(u32::to_le_bytes)
        .concat()
    );
    assert_eq!(
        util.property("fw-regions").unwrap(),
        [0u32, 131072, 131072, 2097152, 2228224, 2097152]
            .map(u32::to_le_bytes)
            .concat()
    );
    let chosen = root.child("chosen").unwrap();
    assert_eq!(
        word(chosen.child("manifest-properties").unwrap(), "AAPL,phandle"),
        5
    );
    assert_eq!(chosen.property("image4-supported"), Some([].as_slice()));
    assert_eq!(chosen.property("cs-system-policy").unwrap(), b"default\0");
    assert_eq!(word(chosen, "security-domain"), 1);
    assert_eq!(word(chosen, "secure-boot"), 0);
    assert_eq!(word(chosen, "system-trusted"), 0);
    assert_eq!(word(chosen, "chip-id"), 0xfe00);
    assert_eq!(word(chosen, "board-id"), 0x20);
    assert_eq!(
        chosen.property("unique-chip-id").unwrap(),
        ECID.to_le_bytes()
    );
    assert_eq!(
        chosen.property("unique-device-id").unwrap(),
        [ECID, 0xfe00].map(u64::to_le_bytes).concat()
    );
    assert!(chosen.property("ecid").is_none());
}

#[test]
fn standalone_and_installed_vma2_identity() {
    let root = build_vmapple_adt(&VmappleAdtConfig::new(1, RAM_BASE, RAM, ECID)).unwrap();
    check_product(&AdtNode::decode(&root.encode().unwrap()).unwrap());
    let mut m = Arm64Machine::new(Arm64MachineConfig::vmapple(RAM)).unwrap();
    let args = m.load_xnu_boot(&boot()).unwrap().x[0];
    let installed = tree(&m, args);
    check_product(&installed);
    let chosen = installed.child("chosen").unwrap();
    assert_eq!(word(chosen, "nvram-bank-size"), 4096);
    assert_eq!(word(chosen, "nvram-total-size"), 8192);
    let proxy = chosen.property("nvram-proxy-data").unwrap();
    assert_eq!(proxy.len(), 4096);
    assert_eq!(&proxy[0x22..0x24], &0x81u16.to_le_bytes());
    assert_eq!(&proxy[0x832..0x834], &0x7du16.to_le_bytes());
    let len = read_u32(m.memory(), args + 104);
    assert!(u64::from(len) <= PAGE, "compact ADT has {len} bytes");
}

#[test]
fn headless_reservation_is_writable_resettable_and_excluded_from_kernel_memory() {
    let mut m = Arm64Machine::new(Arm64MachineConfig::vmapple(RAM).with_vcpus(3)).unwrap();
    let args = m.load_xnu_boot(&boot()).unwrap().x[0];
    let mem = m.memory();
    let base = RAM_BASE + RAM - 0x44000 - 0x2c8000;
    for (off, expected) in [
        (24, base - RAM_BASE),
        (40, base),
        (48, 1),
        (56, 2560),
        (64, 640),
        (72, 1136),
        (80, 0x10020),
        (1136, 7),
        (1144, RAM),
    ] {
        assert_eq!(read_u64(mem, args + off), expected, "{off}");
    }
    assert!(read_u64(mem, args + 32) < base);
    let root = tree(&m, args);
    let map = root.child("chosen").unwrap().child("memory-map").unwrap();
    assert_eq!(
        map.property("FrameBuffer").unwrap(),
        [base, 0x2c6000].map(u64::to_le_bytes).concat()
    );
    let last = base + 2560 * 1136 - 4;
    for at in [base, last] {
        mem.write_gpa(Gpa(at), &[0xff; 4]).unwrap();
        assert_eq!(read_u32(mem, at), u32::MAX);
    }
    let bad = XnuBootSpec {
        adt_gpa: base,
        boot_args_gpa: args,
        ..boot()
    };
    assert!(m.load_xnu_boot(&bad).is_err());
    assert_eq!(read_u32(m.memory(), last), u32::MAX);
    m.reset().unwrap();
    for at in [base, last] {
        assert_eq!(read_u32(m.memory(), at), 0);
    }
}

#[test]
fn linuxvirt_keeps_legacy_wire_and_no_product() {
    let mut m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, RAM)).unwrap();
    let args = m.load_xnu_boot(&boot()).unwrap().x[0];
    let mem = m.memory();
    assert_eq!(read_u32(mem, args), 0x0002_0002);
    assert_eq!(read_u64(mem, args + 24), RAM);
    assert_eq!(read_bytes(mem, args + 40, 48), [0; 48]);
    assert_eq!(read_u64(mem, args + 720), 7);
    assert_eq!(read_u64(mem, args + 728), RAM);
    let root = tree(&m, args);
    assert!(root.child("product").is_none());
    let chosen = root.child("chosen").unwrap();
    assert!(chosen.child("manifest-properties").is_none());
    assert!(chosen.property("unique-device-id").is_none());
    let map = chosen.child("memory-map").unwrap();
    assert!(map.property("FrameBuffer").is_none());
    assert_eq!(
        map.property("BootArgs").unwrap(),
        [args, 736].map(u64::to_le_bytes).concat()
    );
}

#[test]
fn explicit_vmapple_video_preserves_pixels_and_rotation_fields() {
    let mut m = Arm64Machine::new(Arm64MachineConfig::vmapple(RAM)).unwrap();
    let base = RAM_BASE + (4 << 20);
    let video = BootVideo {
        base,
        display: 0,
        stride: 4096,
        width: 1024,
        height: 768,
        depth: 0x0302_0120,
    };
    m.memory().write_gpa(Gpa(base), &[0x33; 4]).unwrap();
    let args = m.load_xnu_boot(&XnuBootSpec { video, ..boot() }).unwrap().x[0];
    m.reset().unwrap();
    let mem = m.memory();
    assert_eq!(read_u64(mem, args + 24), RAM);
    assert_eq!(read_u64(mem, args + 32), base + (3 << 20));
    assert_eq!(
        read_bytes(mem, args + 40, 48),
        [base, 0, 4096, 1024, 768, 0x0302_0120]
            .map(u64::to_le_bytes)
            .concat()
    );
    assert_eq!(read_bytes(mem, base, 4), [0x33; 4]);
}
