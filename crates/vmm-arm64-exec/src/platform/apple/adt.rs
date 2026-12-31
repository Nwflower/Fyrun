//! Concrete Apple Device Trees.
use super::adt_vmapple as vmapple;
use crate::gic::state::vcpu_affinity;
use vmm_contracts::VmmError;

const MAX_BYTES: usize = 16 << 20;
const MAX_DEPTH: usize = 64;
const MAX_NODES: usize = 4096;
const MAX_PROPERTIES: usize = 65536;
pub(in crate::platform) const BANK_SIZE: u32 = 8192;
pub(in crate::platform) const CHIP_ID: u32 = 0xfe00;

fn invalid(message: &str) -> VmmError {
    VmmError::InvalidConfig(format!("ADT: {message}"))
}

#[derive(Default)]
struct Budget {
    nodes: usize,
    properties: usize,
}

impl Budget {
    fn enter(&mut self, depth: usize, properties: usize, children: usize) -> Result<(), VmmError> {
        if depth > MAX_DEPTH {
            return Err(invalid("depth limit exceeded"));
        }
        if self.nodes == MAX_NODES || children > MAX_NODES - self.nodes - 1 {
            return Err(invalid("node limit exceeded"));
        }
        if properties > MAX_PROPERTIES - self.properties {
            return Err(invalid("property limit exceeded"));
        }
        self.nodes += 1;
        self.properties += properties;
        Ok(())
    }
}

fn validate_key(key: &[u8]) -> Result<(), VmmError> {
    if !(1..=31).contains(&key.len()) || !key.is_ascii() || key.contains(&0) {
        return Err(invalid(
            "expected 1..=31 non-NUL ASCII bytes in property name",
        ));
    }
    Ok(())
}

/// Ordered properties followed by ordered subtrees. Node names are ordinary properties.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AdtNode {
    pub properties: Vec<(String, Vec<u8>)>,
    pub children: Vec<AdtNode>,
}

impl AdtNode {
    pub fn new(name: &str) -> Self {
        let mut node = Self::default();
        node.string("name", name);
        node
    }

    pub(super) fn push(&mut self, key: &str, value: impl Into<Vec<u8>>) {
        self.properties.push((key.into(), value.into()));
    }

    pub(super) fn string(&mut self, key: &str, value: &str) {
        let mut bytes = value.as_bytes().to_vec();
        bytes.push(0);
        self.push(key, bytes);
    }

    pub(super) fn word(&mut self, key: &str, value: u32) {
        self.push(key, value.to_le_bytes());
    }

    pub fn property(&self, key: &str) -> Option<&[u8]> {
        self.properties
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_slice())
    }

    pub fn child(&self, name: &str) -> Option<&Self> {
        self.children.iter().find(|node| {
            node.property("name")
                .and_then(|bytes| bytes.strip_suffix(&[0]))
                == Some(name.as_bytes())
        })
    }

    pub fn encode(&self) -> Result<Vec<u8>, VmmError> {
        let mut out = Vec::new();
        self.write(&mut out, &mut Budget::default(), 1)?;
        Ok(out)
    }

    fn write(&self, out: &mut Vec<u8>, budget: &mut Budget, depth: usize) -> Result<(), VmmError> {
        budget.enter(depth, self.properties.len(), self.children.len())?;
        if MAX_BYTES - out.len() < 8 {
            return Err(invalid("byte limit exceeded"));
        }
        out.extend_from_slice(&(self.properties.len() as u32).to_le_bytes());
        out.extend_from_slice(&(self.children.len() as u32).to_le_bytes());
        for (key, value) in &self.properties {
            validate_key(key.as_bytes())?;
            // The remaining capacity is 4-byte aligned, so this covers padding as well.
            if value.len() > MAX_BYTES || 36 + value.len() > MAX_BYTES - out.len() {
                return Err(invalid("byte limit exceeded"));
            }
            let mut name = [0; 32];
            name[..key.len()].copy_from_slice(key.as_bytes());
            out.extend_from_slice(&name);
            out.extend_from_slice(&(value.len() as u32).to_le_bytes());
            out.extend_from_slice(value);
            out.resize(out.len().next_multiple_of(4), 0);
        }
        for child in &self.children {
            child.write(out, budget, depth + 1)?;
        }
        Ok(())
    }

    pub fn decode(mut bytes: &[u8]) -> Result<Self, VmmError> {
        if bytes.len() > MAX_BYTES {
            return Err(invalid("byte limit exceeded"));
        }
        let root = Self::read(&mut bytes, &mut Budget::default(), 1)?;
        if !bytes.is_empty() {
            return Err(invalid("trailing bytes"));
        }
        Ok(root)
    }

    fn read(bytes: &mut &[u8], budget: &mut Budget, depth: usize) -> Result<Self, VmmError> {
        let properties = read_word(bytes)? as usize;
        let children = read_word(bytes)? as usize;
        budget.enter(depth, properties, children)?;
        if properties * 36 + children * 8 > bytes.len() {
            return Err(invalid("truncated node"));
        }
        let mut node = Self::default();
        for _ in 0..properties {
            let field = take(bytes, 32)?;
            let end = field
                .iter()
                .position(|&b| b == 0)
                .ok_or_else(|| invalid("unterminated property name"))?;
            validate_key(&field[..end])?;
            if field[end..].iter().any(|&b| b != 0) {
                return Err(invalid("nonzero property name padding"));
            }
            let key = std::str::from_utf8(&field[..end]).map_err(|_| invalid("invalid name"))?;
            let len = read_word(bytes)?;
            if len & 0x8000_0000 != 0 {
                return Err(invalid("template property in concrete tree"));
            }
            let value = take(bytes, len as usize)?;
            let padding = take(bytes, (4 - value.len() % 4) % 4)?;
            if padding.iter().any(|&b| b != 0) {
                return Err(invalid("nonzero value padding"));
            }
            node.push(key, value);
        }
        for _ in 0..children {
            node.children.push(Self::read(bytes, budget, depth + 1)?);
        }
        Ok(node)
    }
}

fn take<'a>(bytes: &mut &'a [u8], len: usize) -> Result<&'a [u8], VmmError> {
    bytes
        .split_off(..len)
        .ok_or_else(|| invalid("truncated field"))
}

fn read_word(bytes: &mut &[u8]) -> Result<u32, VmmError> {
    let (word, rest) = bytes
        .split_first_chunk::<4>()
        .ok_or_else(|| invalid("truncated u32"))?;
    *bytes = rest;
    Ok(u32::from_le_bytes(*word))
}

/// Inputs for a standalone VMApple skeleton, independent of Linux FDT placement.
#[derive(Clone, Copy, Debug)]
pub struct VmappleAdtConfig {
    pub vcpu_count: u16,
    pub ram_base: u64,
    pub ram_size: u64,
    pub ecid: u64,
    pub timebase_hz: u32,
}

impl VmappleAdtConfig {
    pub fn new(vcpu_count: u16, ram_base: u64, ram_size: u64, ecid: u64) -> Self {
        Self {
            vcpu_count,
            ram_base,
            ram_size,
            ecid,
            timebase_hz: crate::platform::timer::DEFAULT_FREQ_HZ as u32,
        }
    }
}

pub(in crate::platform) struct NvramBank {
    pub index: u32,
    pub data: Vec<u8>,
}

fn chrp_checksum(header: &[u8]) -> u8 {
    let sum = u16::from(header[0]) + header[2..16].iter().map(|&b| u16::from(b)).sum::<u16>();
    (1 + (sum - 1) % 255) as u8
}

/// Build a volatile CHRP v1 bank with an empty 2 KiB common area.
pub(in crate::platform) fn nvram_bank(size: u32) -> NvramBank {
    let mut bank = vec![0u8; size as usize];
    let free = 0x20 + 16 + 0x800;
    for (start, end, signature, name) in [
        (0, 0x20, 0x5a, &b"nvram"[..]),
        (0x20, free, 0x70, &b"common"[..]),
        (free, bank.len(), 0x7f, &[0x77; 12][..]),
    ] {
        let header = &mut bank[start..start + 16];
        header[0] = signature;
        header[2..4].copy_from_slice(&(((end - start) / 16) as u16).to_le_bytes());
        header[4..4 + name.len()].copy_from_slice(name);
        header[1] = chrp_checksum(header);
    }
    let checksum = adler(&bank);
    bank[16..20].copy_from_slice(&checksum);
    NvramBank {
        index: 0,
        data: bank,
    }
}

fn adler(bank: &[u8]) -> [u8; 4] {
    // Apple stores Adler-32 of the generation field and all subsequent bytes.
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in &bank[20..] {
        a = (a + u32::from(byte)) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16 | a).to_le_bytes()
}

pub(in crate::platform) fn nvram_generation(bank: &[u8]) -> Option<u32> {
    if bank.len() < 32
        || bank[0] != 0x5a
        || &bank[2..9] != b"\x02\0nvram"
        || bank[1] != chrp_checksum(bank)
        || bank[16..20] != adler(bank)
    {
        return None;
    }
    Some(u32::from_le_bytes(bank[20..24].try_into().ok()?))
}

fn chosen(cfg: &VmappleAdtConfig, ram: &[u8], bank: &NvramBank) -> AdtNode {
    let bank_size = bank.data.len() as u32;
    let mut chosen = AdtNode::new("chosen");
    chosen.string("osenvironment", "main");
    let mut syscfg = [0; 24];
    syscfg[..4].copy_from_slice(b"SCfg");
    syscfg[4..8].copy_from_slice(&24u32.to_le_bytes());
    syscfg[8..12].copy_from_slice(&24u32.to_le_bytes());
    chosen.push("syscfg-v2-data", syscfg);
    chosen.word("nvram-total-size", bank_size * 2);
    chosen.word("nvram-bank-size", bank_size);
    chosen.word("nvram-bank-count", 2);
    chosen.word("nvram-current-bank", bank.index);
    chosen.push("nvram-proxy-data", bank.data.as_slice());
    chosen.push("pram", [0; 256]);
    chosen.push("unique-chip-id", cfg.ecid.to_le_bytes());
    chosen.word("chip-id", CHIP_ID);
    chosen.word("board-id", 0x20);
    chosen.string("crypto-hash-method", "sha2-384");
    for key in [
        "secure-boot",
        "system-trusted",
        "production-cert",
        "certificate-production-status",
        "certificate-security-mode",
        "effective-production-status-ap",
        "effective-security-mode-ap",
        "effective-production-status-sep",
        "effective-security-mode-sep",
        "mix-n-match-prevention-status",
    ] {
        chosen.word(key, 0);
    }
    chosen.word("non-apple-or-untrusted-code", 1);
    let mut asmb = AdtNode::new("asmb");
    for node in [&mut chosen, &mut asmb] {
        node.push("lp-sip0", 0u64.to_le_bytes());
        node.word("lp-sip1", 0);
    }
    chosen.children.push(asmb);
    chosen.push("dram-base", cfg.ram_base.to_le_bytes());
    chosen.push("dram-size", cfg.ram_size.to_le_bytes());
    let mut map = AdtNode::new("memory-map");
    map.push("RAM", ram);
    chosen.children.push(map);
    chosen
}

pub fn build_vmapple_adt(cfg: &VmappleAdtConfig) -> Result<AdtNode, VmmError> {
    let m = crate::platform::Arm64MachineConfig::vmapple(cfg.ram_size).address_map();
    build_tree(cfg, &m, &nvram_bank(BANK_SIZE))
}

fn build_tree(
    cfg: &VmappleAdtConfig,
    m: &crate::platform::Arm64AddressMap,
    bank: &NvramBank,
) -> Result<AdtNode, VmmError> {
    let apple = m.gicv2m.is_some();
    if !(1..=64).contains(&cfg.vcpu_count) || cfg.timebase_hz == 0 {
        return Err(invalid("expected 1..=64 CPUs and a nonzero timebase"));
    }
    if cfg.ram_base < crate::platform::RAM_BASE
        || cfg.ram_size == 0
        || !(cfg.ram_base | cfg.ram_size).is_multiple_of(0x4000)
        || cfg.ram_base.checked_add(cfg.ram_size).is_none()
    {
        return Err(invalid("invalid or unaligned VMApple RAM range"));
    }
    let mut root = AdtNode::new("device-tree");
    root.push(
        "compatible",
        b"VMA2MACOSAP\0VirtualMac2,1\0AppleVirtualPlatformARM\0".as_slice(),
    );
    root.string("model", "VirtualMac2,1");
    root.word("#address-cells", 2);
    root.word("#size-cells", 2);
    let mut cpus = AdtNode::new("cpus");
    for id in 0..cfg.vcpu_count {
        let mut cpu = AdtNode::new(&format!("cpu{id}"));
        cpu.string("device_type", "cpu");
        cpu.string("compatible", "ARM,v8");
        cpu.word("cpu-id", u32::from(id));
        cpu.word("reg", vcpu_affinity(usize::from(id)));
        cpu.string("state", if id == 0 { "running" } else { "waiting" });
        if apple {
            vmapple::cpu_properties(&mut cpu, id, cfg.timebase_hz);
        } else {
            cpu.word("timebase-frequency", cfg.timebase_hz);
        }
        cpus.children.push(cpu);
    }
    let mut io = AdtNode::new("arm-io");
    io.string("compatible", "arm-io,vmapple1");
    io.word("#address-cells", 2);
    io.word("#size-cells", 2);
    if let Some(frame) = m.gicv2m {
        vmapple::devices(&mut io, m, frame, cfg.timebase_hz);
    } else {
        io.string("device_type", "vmapple1-io");
        io.push("ranges", []);
        let mut uart = AdtNode::mmio("uart", m.pl011, m.pl011_size);
        uart.string("compatible", "arm,pl011");
        io.children
            .extend([uart, AdtNode::mmio("pcie", m.ecam, m.ecam_size)]);
    }
    let ram = [cfg.ram_base.to_le_bytes(), cfg.ram_size.to_le_bytes()].concat();
    let mut memory = AdtNode::new("memory");
    memory.string("device_type", "memory");
    memory.push("reg", ram.as_slice());
    let mut defaults = AdtNode::new("defaults");
    defaults.word("vmm-present", 1);
    root.children.extend([
        cpus,
        io,
        memory,
        chosen(cfg, &ram, bank),
        defaults,
        AdtNode::new("options"),
    ]);
    if apple {
        vmapple::board_properties(&mut root, cfg.ecid)?;
    }
    Ok(root)
}

pub(in crate::platform) fn pair(address: u64, length: u64) -> Vec<u8> {
    [address.to_le_bytes(), length.to_le_bytes()].concat()
}

impl AdtNode {
    pub(super) fn named_mut(&mut self, name: &str) -> Result<&mut Self, VmmError> {
        self.children
            .iter_mut()
            .find(|node| {
                node.property("name").and_then(|s| s.strip_suffix(&[0])) == Some(name.as_bytes())
            })
            .ok_or_else(|| invalid("missing boot node"))
    }

    pub(super) fn mmio(name: &str, base: u64, size: u64) -> Self {
        let mut node = Self::new(name);
        node.push("reg", pair(base, size));
        node
    }
}

pub(in crate::platform) fn boot_tree(
    machine: &crate::platform::Arm64Machine,
    spec: &crate::platform::XnuBootSpec<'_>,
    kernel: &crate::platform::apple::xnu_image::Kernel<'_>,
    video_size: u64,
    args_size: u64,
    info: &crate::platform::XnuBootInfo,
    bank: &NvramBank,
) -> Result<Vec<u8>, VmmError> {
    use crate::platform::{AUX_BASE, AUX_SIZE, GITS_TRANSLATER_GPA, pci_requester_id};
    let cfg = machine.config();
    let m = cfg.address_map();
    let p = &cfg.platform;
    let timebase_hz = cfg
        .cntfrq_hz
        .try_into()
        .map_err(|_| invalid("timebase exceeds u32"))?;
    let mut root = build_tree(
        &VmappleAdtConfig {
            vcpu_count: cfg.vcpu_count,
            ram_base: p.ram_base.0,
            ram_size: p.ram_size,
            ecid: spec.ecid,
            timebase_hz,
        },
        &m,
        bank,
    )?;
    root.string("serial-number", &p.serial_number);
    let io = root.named_mut("arm-io")?;
    let doorbell = if m.gicv2m.is_some() {
        crate::gic::v2m::GICV2M_SETSPI_NS
    } else {
        let mut aux = AdtNode::mmio("vmapple-aux", AUX_BASE, AUX_SIZE);
        aux.push("pool-room", pair(p.pool_room_base.0, p.pool_room_size));
        io.children.push(aux);
        GITS_TRANSLATER_GPA
    };
    let pci = io.named_mut("pcie")?;
    pci.push("mmio", pair(m.pci_mmio, m.pci_mmio_size));
    let mut gpu = AdtNode::new("reims-vgpu");
    let rid = pci_requester_id(vmm_devices::PciSlot::ReimsGraphics as u8, 0);
    let id = machine.devices().gpu.config_read(0, 4)?;
    gpu.word("vendor-id", id & 0xffff);
    gpu.word("device-id", id >> 16);
    gpu.word("requester-id", rid);
    gpu.push("reg", pair(m.ecam + (u64::from(rid) << 12), 4096));
    gpu.push("msi-doorbell", doorbell.to_le_bytes());
    pci.children.push(gpu);
    // IOMobileFramebuffer counts direct arm-io children before the kext loads.
    if m.gicv2m.is_some() && machine.devices().gpu.mock_backend().is_none() {
        let mut display = AdtNode::new("reims-display0");
        display.string("device_type", "display-subsystem");
        io.children.push(display);
    }

    let chosen = root.named_mut("chosen")?;
    chosen.string("boot-args", spec.command_line);
    if m.gicv2m.is_some() {
        chosen.push("random-seed", vmapple::expand_seed(&spec.random_seed));
    } else {
        chosen.push("random-seed", spec.random_seed);
        chosen.push("vmapple-aux", pair(AUX_BASE, AUX_SIZE));
    }
    let map = chosen.named_mut("memory-map")?;
    map.push("Kernel", pair(kernel.base, kernel.end - kernel.base));
    map.push("BootArgs", pair(spec.boot_args_gpa, args_size));
    if video_size != 0 {
        map.push("FrameBuffer", pair(spec.video.base, video_size));
    }
    if let Some((pa, len)) = info.trustcache {
        map.push("TrustCache", pair(pa, len));
    }
    if let Some((pa, len)) = info.ramdisk {
        map.push("RAMDisk", pair(pa, len));
    }
    // The DeviceTree record includes its own encoded size, with a fixed-width value.
    map.push("DeviceTree", pair(spec.adt_gpa, 0));
    let len = root.encode()?.len();
    let map = root.named_mut("chosen")?.named_mut("memory-map")?;
    let (_, value) = map
        .properties
        .iter_mut()
        .find(|(key, _)| key == "DeviceTree")
        .ok_or_else(|| invalid("missing DeviceTree record"))?;
    *value = pair(spec.adt_gpa, len as u64);
    root.encode()
}
