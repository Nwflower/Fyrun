//! GICv3 architectural state shared by the distributor, redistributor, ITS, and CPU interface.
use std::collections::BTreeMap;

pub const SPI_FIRST: u32 = 32;
pub const SPI_COUNT: usize = 988;
pub const SPI_WORDS: usize = SPI_COUNT.div_ceil(64);
pub const LPI_FIRST: u32 = 8192;
pub const LPI_IDBITS: u32 = 15;
pub const MAX_LPI_EXCLUSIVE: u32 = 1 << (LPI_IDBITS + 1);
pub const SPURIOUS: u32 = 1023;
pub const NUM_INTID: u32 = 1020;
pub const PRIORITY_BITS: u8 = 5;
pub const MIN_BPR_NS: u8 = 8 - PRIORITY_BITS;

/// Canonical MPIDR/affinity assigned to vCPU `vcpu`: Aff0 in 0..15, Aff1 = vcpu / 16.
pub fn vcpu_mpidr(vcpu: usize) -> u64 {
    (((vcpu / 16) as u64) << 8) | ((vcpu % 16) as u64)
}

pub fn mpidr_to_vcpu(mpidr: u64) -> Option<usize> {
    if mpidr & !0xffff != 0 {
        return None;
    }
    let aff0 = (mpidr & 0xff) as usize;
    if aff0 > 15 {
        return None;
    }
    Some((((mpidr >> 8) & 0xff) as usize) * 16 + aff0)
}

/// GICR/GICD affinity value (32-bit view of the canonical MPIDR).
pub fn vcpu_affinity(vcpu: usize) -> u32 {
    vcpu_mpidr(vcpu) as u32
}

pub fn affinity_to_vcpu(affinity: u32) -> Option<usize> {
    mpidr_to_vcpu(u64::from(affinity))
}

pub const IDREGS: u64 = 0xFFD0;

/// CoreSight ID register at `offset` from the bank base: PIDR4..PIDR7, PIDR0..PIDR3, CIDR0..CIDR3.
pub fn idreg(offset: u64, pidr0: u8) -> u32 {
    if offset < IDREGS {
        return 0;
    }
    match offset - IDREGS {
        0x00 => 0x44,
        0x10 => u32::from(pidr0),
        0x14 => 0xB4,
        0x18 => 0x30, // PIDR2.ArchRev = 3 (GICv3)
        0x20 => 0x0D,
        0x24 => 0xF0,
        0x28 => 0x05,
        0x2C => 0xB1,
        _ => 0,
    }
}

pub const GICD_CTLR_EN_GRP0: u32 = 1;
pub const GICD_CTLR_EN_GRP1NS: u32 = 1 << 1;
pub const GICD_CTLR_ARE_S: u32 = 1 << 4;
pub const GICD_CTLR_ARE_NS: u32 = 1 << 5;
pub const GICD_CTLR_DS: u32 = 1 << 6;

pub const GICR_WAKER_PROCESSOR_SLEEP: u32 = 1 << 1;
pub const GICR_WAKER_CHILDREN_ASLEEP: u32 = 1 << 2;
pub const GICR_CTLR_ENABLE_LPIS: u32 = 1 << 0;

pub const GICR_TYPER_PLPIS: u64 = 1 << 0;
pub const GICR_TYPER_LAST: u64 = 1 << 4;
pub const GICR_TYPER_COMMON_LPI_AFF: u64 = 1 << 24;

pub const GITS_CTLR_ENABLED: u32 = 1 << 0;
pub const GITS_CTLR_QUIESCENT: u32 = 1 << 31;

pub fn bits_get(bits: &[u64; SPI_WORDS], index: usize) -> bool {
    bits[index / 64] & (1u64 << (index % 64)) != 0
}

pub fn bits_set(bits: &mut [u64; SPI_WORDS], index: usize, value: bool) {
    let word = &mut bits[index / 64];
    let mask = 1u64 << (index % 64);
    if value {
        *word |= mask;
    } else {
        *word &= !mask;
    }
}

#[derive(Clone)]
pub struct DistState {
    pub ctlr: u32,
    pub group: [u64; SPI_WORDS],
    pub enable: [u64; SPI_WORDS],
    pub pending: [u64; SPI_WORDS],
    pub active: [u64; SPI_WORDS],
    pub active_g0: [u64; SPI_WORDS],
    pub line: [u64; SPI_WORDS],
    pub priority: [u8; SPI_COUNT],
    pub edge: [u8; SPI_COUNT],
    pub router: [u64; SPI_COUNT],
}

impl Default for DistState {
    fn default() -> Self {
        Self {
            ctlr: GICD_CTLR_ARE_S | GICD_CTLR_ARE_NS,
            group: [u64::MAX; SPI_WORDS],
            enable: [0; SPI_WORDS],
            pending: [0; SPI_WORDS],
            active: [0; SPI_WORDS],
            active_g0: [0; SPI_WORDS],
            line: [0; SPI_WORDS],
            priority: [0x80; SPI_COUNT],
            edge: [0; SPI_COUNT],
            router: [0; SPI_COUNT],
        }
    }
}

impl DistState {
    /// Latch the group on activation. IGROUPR writes affect only future acknowledgements.
    pub(super) fn set_active(&mut self, index: usize, active: bool) {
        if bits_get(&self.active, index) != active {
            bits_set(&mut self.active, index, active);
            bits_set(
                &mut self.active_g0,
                index,
                active && !bits_get(&self.group, index),
            );
        }
    }

    pub fn effective_pending(&self, index: usize) -> bool {
        bits_get(&self.pending, index) || (self.edge[index] == 0 && bits_get(&self.line, index))
    }
}

#[derive(Clone)]
pub struct RedistState {
    pub ctlr: u32,
    pub waker: u32,
    pub propbaser: u64,
    pub pendbaser: u64,
    pub enable: u32,
    pub pending: u32,
    pub active: u32,
    pub active_g0: u32,
    pub group: u32,
    pub line: u32,
    pub priority: [u8; 32],
    pub config: [u32; 2],
}

impl Default for RedistState {
    fn default() -> Self {
        Self {
            ctlr: 0,
            waker: GICR_WAKER_PROCESSOR_SLEEP | GICR_WAKER_CHILDREN_ASLEEP,
            propbaser: 0,
            pendbaser: 0,
            enable: 0,
            pending: 0,
            active: 0,
            active_g0: 0,
            group: u32::MAX,
            line: 0,
            priority: [0x80; 32],
            config: [0; 2],
        }
    }
}

impl RedistState {
    pub(super) fn set_active(&mut self, mask: u32, active: bool) {
        if active {
            self.active_g0 |= mask & !self.active & !self.group;
            self.active |= mask;
        } else {
            self.active_g0 &= !mask;
            self.active &= !mask;
        }
    }

    pub fn awake(&self) -> bool {
        self.waker & GICR_WAKER_CHILDREN_ASLEEP == 0
    }

    pub fn edge(&self, intid: u32) -> bool {
        if intid < 16 {
            return true;
        }
        let word = self.config[1];
        (word >> (2 * (intid % 16))) & 2 != 0
    }

    pub fn effective_pending(&self, intid: u32) -> bool {
        let bit = 1u32 << intid;
        self.pending & bit != 0 || (!self.edge(intid) && self.line & bit != 0)
    }
}

#[derive(Clone, Copy)]
pub struct CpuIfState {
    pub pmr: u8,
    pub bpr0: u8,
    pub bpr1: u8,
    pub ctlr: u64,
    pub igrpen0: u8,
    pub igrpen1: u8,
    pub ap0r0: u32,
    pub ap1r0: u32,
}

impl Default for CpuIfState {
    fn default() -> Self {
        Self {
            pmr: 0,
            bpr0: MIN_BPR_NS - 1,
            bpr1: MIN_BPR_NS,
            ctlr: 0,
            igrpen0: 0,
            igrpen1: 0,
            ap0r0: 0,
            ap1r0: 0,
        }
    }
}

#[derive(Clone, Copy, Default)]
pub struct LpiState {
    pub pending: bool,
    pub active: bool,
    pub target: u16,
    pub priority: u8,
}

#[derive(Clone, Copy, Default)]
pub struct ItEntry {
    pub valid: bool,
    pub intid: u32,
    pub icid: u16,
}

#[derive(Clone, Default)]
pub struct DeviceEntry {
    pub valid: bool,
    pub size: u32,
    pub itt_addr: u64,
    pub events: BTreeMap<u32, ItEntry>,
}

#[derive(Clone, Copy, Default)]
pub struct CollectionEntry {
    pub valid: bool,
    pub rdbase: u16,
}

pub struct ItsState {
    pub ctlr: u32,
    pub cbaser: u64,
    pub cwriter: u64,
    pub creadr: u64,
    pub baser: [u64; 8],
    pub devices: BTreeMap<u32, DeviceEntry>,
    pub collections: BTreeMap<u16, CollectionEntry>,
}

impl Default for ItsState {
    fn default() -> Self {
        let mut baser = [0u64; 8];
        // Device table (type 1) and collection table (type 4), 64 KiB pages, 8-byte entries.
        baser[0] = (1u64 << 56) | (2u64 << 8) | (7u64 << 48);
        baser[1] = (4u64 << 56) | (2u64 << 8) | (7u64 << 48);
        Self {
            ctlr: GITS_CTLR_QUIESCENT,
            cbaser: 0,
            cwriter: 0,
            creadr: 0,
            baser,
            devices: BTreeMap::new(),
            collections: BTreeMap::new(),
        }
    }
}

impl ItsState {
    pub fn typer(&self) -> u64 {
        let physical = 1u64;
        let itt_entry_size = 0x0Bu64 << 4;
        let idbits = 0xFu64 << 8;
        let devbits = 0xFu64 << 13;
        let cidbits = 0xFu64 << 32;
        let cil = 1u64 << 36;
        physical | itt_entry_size | idbits | devbits | cidbits | cil
    }

    pub fn enabled(&self) -> bool {
        self.ctlr & GITS_CTLR_ENABLED != 0
    }
}

pub struct GicState {
    pub dist: DistState,
    pub redist: Vec<RedistState>,
    pub cpuif: Vec<CpuIfState>,
    pub its: ItsState,
    pub lpis: BTreeMap<u32, LpiState>,
}

impl GicState {
    pub fn new(vcpu_count: usize) -> Self {
        Self {
            dist: DistState::default(),
            redist: vec![RedistState::default(); vcpu_count],
            cpuif: vec![CpuIfState::default(); vcpu_count],
            its: ItsState::default(),
            lpis: BTreeMap::new(),
        }
    }
}
