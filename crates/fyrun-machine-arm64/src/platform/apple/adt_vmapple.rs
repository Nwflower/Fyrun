//! VMApple2 SoC offsets and phandles from the VMA2 26B131 device tree.
use super::adt::{AdtNode, pair};
use crate::platform::{Arm64AddressMap, vmapple_cfg};
use fyrun_core::sha256::digest;
use fyrun_types::VmmError;

const SOC: u64 = 0x1000_0000;
const UART: u32 = 0x38;
const GIC: u32 = 0x39;
// VmappleDevices::attach registers only the two implemented PvPanic bytes.
const PVPANIC_SIZE: u64 = 2;

pub(in crate::platform) fn cpu_properties(cpu: &mut AdtNode, id: u16, hz: u32) {
    // The standalone builder also supports synthetic topologies above 32.
    let handle = if id < 32 { 0x13 } else { 0x100 } + u32::from(id);
    cpu.word("AAPL,phandle", handle);
    if id == 0 {
        cpu.word("cpu-version", 0);
    }
    cpu.push("function-enable_core", []);
    cpu.word("interrupt-parent", GIC);
    cpu.push(
        "interrupts",
        [1u32, 1, 23, 1, 1, 1].map(u32::to_le_bytes).concat(),
    );
    for key in [
        "timebase-frequency",
        "clock-frequency",
        "bus-frequency",
        "memory-frequency",
        "peripheral-frequency",
        "fixed-frequency",
    ] {
        cpu.push(key, u64::from(hz).to_le_bytes());
    }
}

// VMA2 26B131 template at 0xa954. String values include their trailing NUL.
fn product() -> AdtNode {
    let mut node = AdtNode::new("product");
    for (key, value) in [
        ("product-name", "Apple Virtual Machine 1"),
        (
            "product-description",
            "virtual machine for ARM-v8.4 with Apple Silicon extensions",
        ),
        ("unique-model", "VMA2MACOSAP"),
        ("sub-product-type", "VirtualMac2,1"),
        ("fdr-product-type", "VirtualMac2,1"),
        ("partition-style", "macOS"),
        ("graphics-featureset-class", "APPLE7"),
        (
            "graphics-featureset-fallbacks",
            "APPLE6:APPLE5:APPLE4:APPLE3:APPLE3v1:APPLE2:APPLE1:GLES2,0",
        ),
        ("compatible-device-fallback", "iPad8,6"),
        ("compatible-app-variant", "MacFamily20,1"),
        ("app-macho-architecture", "arm64"),
        ("chrome-identifier", "0"),
        ("framebuffer-identifier", "0"),
        ("mobiledevice-min-ver", "1853"),
        ("artwork-dynamic-displaymode", "0"),
        ("artwork-device-idiom", "mac"),
        ("artwork-display-gamut", "P3"),
    ] {
        node.string(key, value);
    }
    for (key, value) in [
        ("AAPL,phandle", 0x47),
        ("has-virtualization", 1),
        ("location-reminders", 0),
        ("device-perf-memory-class", 16),
        ("has-applelpm", 0),
        ("builtin-mics", 0),
        ("artwork-device-subtype", 0),
        ("allow-32bit-apps", 1),
        ("has-boot-chime", 0),
        ("sandman-support", 0),
        ("atomic-firmware-update-support", 1),
        ("RF-exposure-separation-distance", 5),
        ("single-stage-boot", 1),
        ("dali-mode", 0),
        ("apple-guest-agent-port", 0x7b4da),
        ("ui-weather-quality", 100),
        ("exclaves-enabled", 0),
        ("dual-iboot-support", 1),
        ("has-exclaves", 0),
        ("assistant", 0),
        ("udid-version", 2),
        ("ephemeral-data-mode", 0),
        ("lockdown-certtype", 0),
        ("dictation", 0),
        ("artwork-scale-factor", 2),
    ] {
        node.word(key, value);
    }
    node.push(
        "product-id",
        [
            0x23, 0xf1, 0x7b, 0xc0, 0x0d, 0xc6, 0xea, 0xb8, 0x16, 0x2e, 0x14, 0x03, 0x3b, 0xea,
            0x91, 0xe0, 0x57, 0xf6, 0x15, 0x10,
        ],
    );
    let mut util = AdtNode::new("util");
    util.word("AAPL,phandle", 0x49);
    util.push("reg", []);
    util.word("low-level-fw-device-info", 1);
    // AUX region ID, byte offset, byte length. Region 2 holds NVRAM.
    let regions = [
        [1u32, 0, 0xa00000],
        [2, 0xa00000, 0x100000],
        [3, 0xb00000, 0x500000],
        [7, 0x1000000, 0x1000],
        [4, 0x1001000, 0x4ff000],
        [5, 0x1500000, 0x500000],
        [6, 0x1a00000, 0x600000],
    ];
    util.push(
        "regions",
        regions
            .into_iter()
            .flatten()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>(),
    );
    util.push(
        "fw-regions",
        [0u32, 0x20000, 0x20000, 0x200000, 0x220000, 0x200000]
            .map(u32::to_le_bytes)
            .concat(),
    );
    node.children.push(util);
    node
}

pub(in crate::platform) fn board_properties(root: &mut AdtNode, ecid: u64) -> Result<(), VmmError> {
    root.word("AAPL,phandle", 1);
    root.children.push(product());
    let cpus = root.named_mut("cpus")?;
    cpus.word("#address-cells", 1);
    cpus.word("#size-cells", 0);
    cpus.word("AAPL,phandle", 0x12);

    let mut pmgr = AdtNode::new("pmgr");
    pmgr.string("compatible", "ARM,psci");
    pmgr.word("AAPL,phandle", 0x35);
    root.children.push(pmgr);

    // Rebuild in 26B131 wire order, including the trailing name property.
    let defaults = root.named_mut("defaults")?;
    defaults.properties.clear();
    defaults.word("AAPL,phandle", 0x46);
    defaults.word("avp-encryption-version", 0);
    defaults.word("kern.vm_compressor", 4);
    defaults.push("ean-storage-present", []);
    defaults.word("serial-device", UART);
    defaults.word("vmm-present", 1);
    defaults.word("force-sep-nonce", 1);
    defaults.word("pmap-max-asids", 0x4000);
    defaults.word("has-xart", 1);
    defaults.push("no-effaceable-storage", []);
    defaults.word("sleep-disabled", 1);
    defaults.string("name", "defaults");
    let chosen = root.named_mut("chosen")?;
    chosen.word("AAPL,phandle", 4);
    chosen.word("security-domain", 1);
    chosen.word("chip-epoch", 1);
    chosen.word("image4-cert-type", 0);
    chosen.push("image4-supported", []);
    // VMA2 26B131 template values before personalization.
    chosen.push("boot-manifest-hash", [0; 48]);
    chosen.push("sidp-rom-manifest-hash", [0; 48]);
    chosen.word("gid-aes-key", 0);
    chosen.word("uid-aes-key", 0);
    chosen.push("boot-nonce", [0; 8]);
    chosen.word("security-downgradable", 1);
    chosen.string("cs-system-policy", "default");
    chosen.string("secureboot-key-scheme", "rsa4096");
    chosen.string("secureboot-certificate-format", "x509");
    chosen.push("boot-type", *b"local\0\0\0\0\0\0\0");
    let mut udid = [0; 16];
    udid[..8].copy_from_slice(&ecid.to_le_bytes());
    udid[8..12].copy_from_slice(&super::adt::CHIP_ID.to_le_bytes());
    chosen.push("unique-device-id", udid);
    chosen.named_mut("asmb")?.word("AAPL,phandle", 0x10);
    // AppleImage4 requires the container even without an installed manifest.
    let mut manifest = AdtNode::new("manifest-properties");
    manifest.word("AAPL,phandle", 5);
    chosen.children.push(manifest);
    let map = chosen.named_mut("memory-map")?;
    map.word("AAPL,phandle", 0x0a);
    map.string("kernel-only", "true");
    // Below the first SoC window, so describe the physical address at root.
    root.children.push(AdtNode::mmio(
        "vmapple-cfg",
        0x0040_0000,
        vmapple_cfg::SIZE as u64,
    ));
    Ok(())
}

/// Preserve the caller's 64 bytes of entropy and expand to the template width.
pub(in crate::platform) fn expand_seed(seed: &[u8; 64]) -> [u8; 256] {
    let mut bytes = [0; 256];
    bytes[..64].copy_from_slice(seed);
    for (i, chunk) in bytes[64..].as_chunks_mut::<32>().0.iter_mut().enumerate() {
        chunk.copy_from_slice(&digest(
            &[b"VMA2/ADT/seed".as_slice(), seed, &[i as u8]].concat(),
        ));
    }
    bytes
}

pub(in crate::platform) fn devices(io: &mut AdtNode, m: &Arm64AddressMap, frame: u64, hz: u32) {
    io.string("device_type", "vmapple2-io");
    io.string("soc-generation", "VMApple2");
    io.word("AAPL,phandle", 0x36);
    io.push(
        "ranges",
        [0, SOC, 0x7000_0000, 0x7000_0000, 0x8000_0000, 0x8000_0000]
            .map(u64::to_le_bytes)
            .concat(),
    );

    let mut uart = AdtNode::mmio("uart0", m.pl011 - SOC, m.pl011_size);
    uart.string("compatible", "arm,pl011");
    uart.word("AAPL,phandle", UART);

    let mut gic = AdtNode::new("gic");
    gic.string("device_type", "interrupt-controller");
    gic.string("interrupt-controller", "master");
    gic.string("compatible", "gic,vmapple1\0ARM,gicv3");
    gic.word("AAPL,phandle", GIC);
    gic.word("#interrupt-cells", 2);
    gic.word("#address-cells", 0);
    gic.push(
        "reg",
        [
            pair(m.gicd - SOC, m.gicd_size),
            pair(m.gicr - SOC, m.gicr_size),
            pair(frame - SOC, m.gicv2m_size),
        ]
        .concat(),
    );

    let mut pci = AdtNode::mmio("pcie", m.ecam - SOC, m.ecam_size);
    pci.string("device_type", "pci");
    pci.string("compatible", "pcie,vmapple1");
    pci.word("AAPL,phandle", 0x3f);
    pci.word("#address-cells", 3);
    pci.word("#size-cells", 2);
    pci.word("device-interrupt-parent", GIC);
    pci.word("msi-frame-index", 2);
    pci.word("interrupt-base", 64);
    pci.push("bus-range", [0u32, 8].map(u32::to_le_bytes).concat());
    pci.push("dev-range", [0u32, 255].map(u32::to_le_bytes).concat());
    let mut ranges = 0x0200_0000u32.to_le_bytes().to_vec();
    ranges.extend(m.pci_mmio.to_le_bytes());
    ranges.extend(pair(m.pci_mmio - SOC, m.pci_mmio_size));
    pci.push("ranges", ranges);

    let mut timer = AdtNode::new("timer");
    timer.string("compatible", "arm,armv8-timer");
    timer.word("clock-frequency", hz);
    let mut aes = AdtNode::new("aes");
    aes.string("device_type", "aes");
    aes.string("compatible", "aes,s8000");
    aes.word("AAPL,phandle", 0x37);
    aes.word("interrupt-parent", GIC);
    aes.push("interrupts", [50u32, 1].map(u32::to_le_bytes).concat());
    aes.word("clock-gates", 0x30);
    aes.word("aes-version", 3);
    aes.push(
        "reg",
        [pair(0x2022_0000, 0x4000), pair(0x2023_0000, 0x4000)].concat(),
    );
    let mut pl031 = AdtNode::mmio("pl031-rtc", m.pl031 - SOC, m.pl031_size);
    pl031.string("compatible", "ARM,pl031");
    pl031.word("AAPL,phandle", 0x3d);
    io.children.extend([
        uart,
        gic,
        pci,
        timer,
        aes,
        pl031,
        AdtNode::mmio("pl061-buttons", 0x1006_0000, 4096),
        AdtNode::mmio("pvpanic", 0x1007_0000, PVPANIC_SIZE),
        AdtNode::mmio("bdif", 0x2000_0000, 2 << 20),
        AdtNode::mmio("avp-rtc", 0x2024_0000, 4096),
    ]);
}
