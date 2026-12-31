use super::{invalid, smbios::EntryPoint};
use vmm_contracts::{MemoryLayout, VmmError};

#[derive(Clone, Copy, Debug)]
pub struct CpuTopology {
    pub sockets: u8,
    pub cores: u8,
    pub threads: u8,
    /// Exclusive upper bound on APIC IDs (including possible CPUs).
    pub apic_limit: u16,
}
impl CpuTopology {
    pub fn count(self) -> Result<u16, VmmError> {
        let count = u32::from(self.sockets) * u32::from(self.cores) * u32::from(self.threads);
        if count == 0 || count > u32::from(self.apic_limit) || self.apic_limit > 254 {
            return Err(invalid("invalid xAPIC topology"));
        }
        Ok(count as u16)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Dimm {
    pub mib: u32,
    pub speed_mt_s: u16,
    pub memory_type: u8,
    pub form_factor: u8,
}

#[derive(Clone, Copy, Debug)]
pub struct Window {
    pub base: u64,
    pub size: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct Hpet {
    pub base: u64,
    pub block_id: u32,
    pub min_tick: u16,
}

#[derive(Clone, Copy, Debug)]
pub struct PmConfig {
    pub base: u16,
    pub timer_32bit: bool,
    pub s5: u8,
}
impl PmConfig {
    pub fn validate(self) -> Result<(), VmmError> {
        let start = u32::from(self.base);
        if start == 0
            || self.s5 > 7
            || start + 12 > 65536
            || !start.is_multiple_of(4)
            || [(0x300, 0x320), (0x510, 0x51c), (0xcf8, 0xd00)]
                .iter()
                .any(|&(a, b)| start < b && start + 12 > a)
        {
            return Err(invalid("invalid PM block or S5 value"));
        }
        Ok(())
    }
}

/// Declarative PCI0 child for machine-provided devices, without raw AML injection.
#[derive(Clone, Debug)]
pub struct PciChild {
    pub name: [u8; 4],
    pub slot: u8,
    pub function: u8,
    pub compatible_id: Option<String>,
}

#[derive(Clone, Debug)]
pub struct PlatformConfig {
    pub memory: MemoryLayout,
    pub ram_bytes: u64,
    pub mmio64: Option<Window>,
    pub shared_pool: Option<Window>,
    pub reserved_end: u64,
    pub code_len: u64,
    pub vars_len: u64,
    pub cpu: CpuTopology,
    pub nographic: bool,
    pub smc_present: bool,
    pub pm: PmConfig,
    pub hpet: Option<Hpet>,
    pub legacy_rsdp: bool,
    pub pci_children: Vec<PciChild>,
    pub smbios: EntryPoint,
    pub smbios_address: u64,
    pub uuid: [u8; 16],
    pub product: String,
    /// Empty vector uses one populated DIMM matching RAM. Zero MiB denotes an empty slot.
    pub dimms: Vec<Dimm>,
    pub apple_processor_type: Option<u16>,
}
impl Default for PlatformConfig {
    fn default() -> Self {
        Self {
            memory: MemoryLayout::macos_q35(),
            ram_bytes: 4 * MemoryLayout::GIB,
            mmio64: None,
            shared_pool: None,
            reserved_end: 0,
            code_len: 3 * MemoryLayout::MIB,
            vars_len: MemoryLayout::MIB,
            cpu: CpuTopology {
                sockets: 1,
                cores: 2,
                threads: 2,
                apic_limit: 4,
            },
            nographic: false,
            smc_present: true,
            pm: PmConfig {
                base: 0x600,
                timer_32bit: false,
                s5: 0,
            },
            hpet: None,
            legacy_rsdp: false,
            pci_children: Vec::new(),
            smbios: EntryPoint::Auto,
            smbios_address: 0,
            uuid: [0; 16],
            product: "Reims Q35".into(),
            dimms: Vec::new(),
            apple_processor_type: None,
        }
    }
}
