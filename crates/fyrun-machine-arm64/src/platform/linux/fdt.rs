//! Pure-Rust Flattened Device Tree (DTB) generator for the ARM64 `vmapple` machine.
use crate::gic::state::vcpu_mpidr;
use crate::platform::irq::pci_intx_gsi;
use crate::platform::{
    AUX_BASE, AUX_SIZE, ECAM_BASE, ECAM_SIZE, GICD_BASE, GICD_SIZE, GICR_BASE, GICR_FRAME_SIZE,
    ITS_BASE, ITS_SIZE, PCI_MMIO_BASE, PCI_MMIO_SIZE, PL011_BASE, PL011_SIZE, RTC_BASE, RTC_SIZE,
};
use fyrun_types::{VmapplePlatformConfig, VmmError};
use std::collections::BTreeMap;

pub const FDT_MAGIC: u32 = 0xD00D_FEED;
const FDT_BEGIN_NODE: u32 = 1;
const FDT_END_NODE: u32 = 2;
const FDT_PROP: u32 = 3;
const FDT_END: u32 = 9;
const HEADER_SIZE: usize = 40;
const MEMRSV_SIZE: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FdtHeader {
    pub magic: u32,
    pub totalsize: u32,
    pub off_dt_struct: u32,
    pub off_dt_strings: u32,
    pub off_mem_rsvmap: u32,
    pub version: u32,
    pub last_comp_version: u32,
    pub boot_cpuid_phys: u32,
    pub size_dt_strings: u32,
    pub size_dt_struct: u32,
}

fn be_u32(bytes: &[u8], offset: usize) -> Result<u32, VmmError> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| VmmError::VmState("truncated FDT header".into()))?;
    Ok(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

pub fn parse_header(bytes: &[u8]) -> Result<FdtHeader, VmmError> {
    let header = FdtHeader {
        magic: be_u32(bytes, 0)?,
        totalsize: be_u32(bytes, 4)?,
        off_dt_struct: be_u32(bytes, 8)?,
        off_dt_strings: be_u32(bytes, 12)?,
        off_mem_rsvmap: be_u32(bytes, 16)?,
        version: be_u32(bytes, 20)?,
        last_comp_version: be_u32(bytes, 24)?,
        boot_cpuid_phys: be_u32(bytes, 28)?,
        size_dt_strings: be_u32(bytes, 32)?,
        size_dt_struct: be_u32(bytes, 36)?,
    };
    if header.magic != FDT_MAGIC {
        return Err(VmmError::VmState("invalid FDT magic".into()));
    }
    if header.totalsize as usize != bytes.len() || header.version < 16 {
        return Err(VmmError::VmState("invalid FDT totalsize/version".into()));
    }
    Ok(header)
}

struct FdtBuilder {
    structure: Vec<u8>,
    strings: Vec<u8>,
    string_offsets: BTreeMap<String, u32>,
    next_phandle: u32,
}

impl FdtBuilder {
    fn new() -> Self {
        Self {
            structure: Vec::new(),
            strings: Vec::new(),
            string_offsets: BTreeMap::new(),
            next_phandle: 1,
        }
    }

    fn phandle(&mut self) -> u32 {
        let value = self.next_phandle;
        self.next_phandle += 1;
        value
    }

    fn token(&mut self, token: u32) {
        self.structure.extend_from_slice(&token.to_be_bytes());
    }

    fn pad(&mut self) {
        while !self.structure.len().is_multiple_of(4) {
            self.structure.push(0);
        }
    }

    fn begin_node(&mut self, name: &str) {
        self.token(FDT_BEGIN_NODE);
        self.structure.extend_from_slice(name.as_bytes());
        self.structure.push(0);
        self.pad();
    }

    fn end_node(&mut self) {
        self.token(FDT_END_NODE);
    }

    fn string_offset(&mut self, name: &str) -> u32 {
        if let Some(&offset) = self.string_offsets.get(name) {
            return offset;
        }
        let offset = self.strings.len() as u32;
        self.strings.extend_from_slice(name.as_bytes());
        self.strings.push(0);
        self.string_offsets.insert(name.to_owned(), offset);
        offset
    }

    fn prop(&mut self, name: &str, data: &[u8]) {
        let nameoff = self.string_offset(name);
        self.token(FDT_PROP);
        self.structure
            .extend_from_slice(&(data.len() as u32).to_be_bytes());
        self.structure.extend_from_slice(&nameoff.to_be_bytes());
        self.structure.extend_from_slice(data);
        self.pad();
    }

    fn prop_empty(&mut self, name: &str) {
        self.prop(name, &[]);
    }

    fn prop_str(&mut self, name: &str, value: &str) {
        let mut bytes = value.as_bytes().to_vec();
        bytes.push(0);
        self.prop(name, &bytes);
    }

    fn prop_strings(&mut self, name: &str, values: &[&str]) {
        let mut bytes = Vec::new();
        for value in values {
            bytes.extend_from_slice(value.as_bytes());
            bytes.push(0);
        }
        self.prop(name, &bytes);
    }

    fn prop_cells(&mut self, name: &str, cells: &[u32]) {
        let mut bytes = Vec::with_capacity(cells.len() * 4);
        for cell in cells {
            bytes.extend_from_slice(&cell.to_be_bytes());
        }
        self.prop(name, &bytes);
    }

    fn prop_reg(&mut self, base: u64, size: u64) {
        let cells = [
            (base >> 32) as u32,
            base as u32,
            (size >> 32) as u32,
            size as u32,
        ];
        self.prop_cells("reg", &cells);
    }

    fn finish(mut self) -> Vec<u8> {
        self.token(FDT_END);
        let struct_offset = HEADER_SIZE + MEMRSV_SIZE;
        let strings_offset = struct_offset + self.structure.len();
        let mut total = strings_offset + self.strings.len();
        while !total.is_multiple_of(8) {
            total += 1;
        }
        let mut out = Vec::with_capacity(total);
        for value in [
            FDT_MAGIC,
            total as u32,
            struct_offset as u32,
            strings_offset as u32,
            HEADER_SIZE as u32,
            17,
            16,
            0,
            self.strings.len() as u32,
            self.structure.len() as u32,
        ] {
            out.extend_from_slice(&value.to_be_bytes());
        }
        out.extend_from_slice(&[0u8; MEMRSV_SIZE]);
        out.extend_from_slice(&self.structure);
        out.extend_from_slice(&self.strings);
        out.resize(total, 0);
        out
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FdtChosen {
    pub cmdline: Option<String>,
    pub initrd_range: Option<(u64, u64)>,
    /// Advertise only INTx for PCI when the interrupt controller lacks an ITS.
    pub no_its: bool,
}

pub fn build_vmapple_fdt(
    config: &VmapplePlatformConfig,
    vcpu_count: u16,
) -> Result<Vec<u8>, VmmError> {
    build_vmapple_fdt_with_chosen(config, vcpu_count, &FdtChosen::default())
}

pub fn build_vmapple_fdt_with_chosen(
    config: &VmapplePlatformConfig,
    vcpu_count: u16,
    chosen: &FdtChosen,
) -> Result<Vec<u8>, VmmError> {
    if vcpu_count == 0 || vcpu_count > 64 {
        return Err(VmmError::InvalidConfig(format!(
            "FDT vcpu_count {vcpu_count} outside 1..=64"
        )));
    }
    if config.ram_size == 0 {
        return Err(VmmError::InvalidConfig(
            "FDT ram_size must be non-zero".into(),
        ));
    }
    if let Some(cmdline) = &chosen.cmdline
        && cmdline.contains('\0')
    {
        return Err(VmmError::InvalidConfig(
            "FDT bootargs must not contain NUL bytes".into(),
        ));
    }
    if let Some((start, end)) = chosen.initrd_range {
        let ram_end = config
            .ram_base
            .0
            .checked_add(config.ram_size)
            .ok_or_else(|| VmmError::InvalidConfig("FDT RAM range overflow".into()))?;
        if start > end || start < config.ram_base.0 || end > ram_end {
            return Err(VmmError::InvalidConfig(format!(
                "FDT initrd range {start:#x}..{end:#x} outside RAM"
            )));
        }
    }
    let mut b = FdtBuilder::new();
    let gic_phandle = b.phandle();
    let its_phandle = b.phandle();
    let cpu_phandles: Vec<u32> = (0..vcpu_count).map(|_| b.phandle()).collect();

    b.begin_node("");
    b.prop_cells("#address-cells", &[2]);
    b.prop_cells("#size-cells", &[2]);
    b.prop_strings("compatible", &["apple,vmapple", "arm,virt"]);
    b.prop_str("model", "Apple VMApple (FyRun)");
    b.prop_cells("interrupt-parent", &[gic_phandle]);
    b.prop_str("serial-number", &config.serial_number);

    b.begin_node("cpus");
    b.prop_cells("#address-cells", &[1]);
    b.prop_cells("#size-cells", &[0]);
    for (index, &phandle) in cpu_phandles.iter().enumerate() {
        let mpidr = vcpu_mpidr(index) as u32;
        b.begin_node(&format!("cpu@{mpidr:x}"));
        b.prop_str("device_type", "cpu");
        b.prop_str("compatible", "arm,armv8");
        b.prop_cells("reg", &[mpidr]);
        b.prop_str("enable-method", "psci");
        b.prop_cells("phandle", &[phandle]);
        b.end_node();
    }
    b.end_node();

    b.begin_node("psci");
    b.prop_strings("compatible", &["arm,psci-1.0", "arm,psci-0.2"]);
    b.prop_str("method", "hvc");
    b.end_node();

    b.begin_node(&format!("memory@{:x}", config.ram_base.0));
    b.prop_str("device_type", "memory");
    b.prop_reg(config.ram_base.0, config.ram_size);
    b.end_node();

    b.begin_node(&format!("intc@{:x}", GICD_BASE));
    b.prop_str("compatible", "arm,gic-v3");
    b.prop_cells("#interrupt-cells", &[3]);
    b.prop_empty("interrupt-controller");
    b.prop_cells("#address-cells", &[2]);
    b.prop_cells("#size-cells", &[2]);
    b.prop_empty("ranges");
    b.prop_cells(
        "reg",
        &[
            (GICD_BASE >> 32) as u32,
            GICD_BASE as u32,
            (GICD_SIZE >> 32) as u32,
            GICD_SIZE as u32,
            (GICR_BASE >> 32) as u32,
            GICR_BASE as u32,
            ((u64::from(vcpu_count) * GICR_FRAME_SIZE) >> 32) as u32,
            (u64::from(vcpu_count) * GICR_FRAME_SIZE) as u32,
        ],
    );
    b.prop_cells("phandle", &[gic_phandle]);
    if !chosen.no_its {
        b.begin_node(&format!("its@{:x}", ITS_BASE));
        b.prop_str("compatible", "arm,gic-v3-its");
        b.prop_empty("msi-controller");
        b.prop_cells("#msi-cells", &[1]);
        b.prop_reg(ITS_BASE, ITS_SIZE);
        b.prop_cells("phandle", &[its_phandle]);
        b.end_node();
    }
    b.end_node();

    b.begin_node("timer");
    b.prop_str("compatible", "arm,armv8-timer");
    b.prop_cells("interrupts", &[1, 13, 4, 1, 14, 4, 1, 11, 4, 1, 10, 4]);
    b.end_node();

    let clock = b.phandle();
    b.begin_node("apb-clock");
    b.prop_str("compatible", "fixed-clock");
    b.prop_cells("#clock-cells", &[0]);
    b.prop_cells("clock-frequency", &[24_000_000]);
    b.prop_cells("phandle", &[clock]);
    b.end_node();

    b.begin_node(&format!("pl011@{:x}", PL011_BASE));
    b.prop_strings("compatible", &["arm,pl011", "arm,primecell"]);
    b.prop_cells("clocks", &[clock, clock]);
    b.prop_strings("clock-names", &["uartclk", "apb_pclk"]);
    b.prop_reg(PL011_BASE, PL011_SIZE);
    b.prop_cells("interrupts", &[0, 1, 4]);
    b.end_node();

    b.begin_node(&format!("rtc@{:x}", RTC_BASE));
    b.prop_strings("compatible", &["arm,pl031", "arm,primecell"]);
    b.prop_cells("clocks", &[clock]);
    b.prop_str("clock-names", "apb_pclk");
    b.prop_reg(RTC_BASE, RTC_SIZE);
    b.prop_cells("interrupts", &[0, 2, 4]);
    b.end_node();

    b.begin_node(&format!("pci@{:x}", ECAM_BASE));
    b.prop_str("compatible", "pci-host-ecam-generic");
    b.prop_str("device_type", "pci");
    b.prop_cells("#address-cells", &[3]);
    b.prop_cells("#size-cells", &[2]);
    b.prop_cells("#interrupt-cells", &[1]);
    b.prop_reg(ECAM_BASE, ECAM_SIZE);
    b.prop_cells("bus-range", &[0, 0]);
    b.prop_cells(
        "ranges",
        &[
            0x0200_0000,
            0,
            PCI_MMIO_BASE as u32,
            0,
            PCI_MMIO_BASE as u32,
            0,
            PCI_MMIO_SIZE as u32,
        ],
    );
    b.prop_cells("interrupt-parent", &[gic_phandle]);
    b.prop_cells("interrupt-map-mask", &[0xf800, 0, 0, 0x7]);
    let mut map = Vec::with_capacity(32 * 4 * 10);
    for slot in 0..32u8 {
        for pin in 0..4u8 {
            map.extend_from_slice(&[
                u32::from(slot) << 11,
                0,
                0,
                u32::from(pin) + 1,
                gic_phandle,
                0,
                0,
                0,
                pci_intx_gsi(slot, pin),
                4,
            ]);
        }
    }
    b.prop_cells("interrupt-map", &map);
    if !chosen.no_its {
        b.prop_cells("msi-parent", &[its_phandle]);
        b.prop_cells("msi-map", &[0, its_phandle, 0, 0x1_0000]);
    }
    b.end_node();

    b.begin_node(&format!("vmapple-aux@{:x}", AUX_BASE));
    b.prop_str("compatible", "apple,vmapple-aux");
    b.prop_reg(AUX_BASE, AUX_SIZE);
    b.prop_str("serial-number", &config.serial_number);
    b.end_node();

    b.begin_node("chosen");
    b.prop_str("stdout-path", "/pl011@9000000");
    if let Some(cmdline) = &chosen.cmdline {
        b.prop_str("bootargs", cmdline);
    }
    if let Some((start, end)) = chosen.initrd_range {
        b.prop_cells("linux,initrd-start", &[(start >> 32) as u32, start as u32]);
        b.prop_cells("linux,initrd-end", &[(end >> 32) as u32, end as u32]);
    }
    b.end_node();

    b.end_node();
    let dtb = b.finish();
    if dtb.len() > 2 * 1024 * 1024 {
        return Err(VmmError::InvalidConfig("FDT exceeds 2 MiB".into()));
    }
    Ok(dtb)
}
