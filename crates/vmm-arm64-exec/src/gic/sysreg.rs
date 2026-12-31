//! GICv3 CPU interface (`ICC_*_EL1`) system registers and interrupt prioritization.
use super::state::{
    GICD_CTLR_DS, GICD_CTLR_EN_GRP0, GICD_CTLR_EN_GRP1NS, GICR_CTLR_ENABLE_LPIS, GicState,
    LPI_FIRST, MAX_LPI_EXCLUSIVE, MIN_BPR_NS, NUM_INTID, PRIORITY_BITS, SPI_COUNT, SPI_FIRST,
    SPURIOUS, affinity_to_vcpu, bits_get, bits_set, vcpu_affinity,
};
use vmm_contracts::{Gpa, GuestMemory, VmmError};

pub const ICC_PMR_EL1: u16 = 0xC230;
pub const ISR_EL1: u16 = 0xC608;
pub const ICC_IAR0_EL1: u16 = 0xC640;
pub const ICC_EOIR0_EL1: u16 = 0xC641;
pub const ICC_HPPIR0_EL1: u16 = 0xC642;
pub const ICC_AP0R0_EL1: u16 = 0xC644;
pub const ICC_SGI0R_EL1: u16 = 0xC65F;
pub const ICC_BPR0_EL1: u16 = 0xC643;
pub const ICC_AP1R0_EL1: u16 = 0xC648;
pub const ICC_DIR_EL1: u16 = 0xC659;
pub const ICC_RPR_EL1: u16 = 0xC65B;
pub const ICC_SGI1R_EL1: u16 = 0xC65D;
pub const ICC_IAR1_EL1: u16 = 0xC660;
pub const ICC_EOIR1_EL1: u16 = 0xC661;
pub const ICC_HPPIR1_EL1: u16 = 0xC662;
pub const ICC_BPR1_EL1: u16 = 0xC663;
pub const ICC_CTLR_EL1: u16 = 0xC664;
pub const ICC_SRE_EL1: u16 = 0xC665;
pub const ICC_IGRPEN0_EL1: u16 = 0xC666;
pub const ICC_IGRPEN1_EL1: u16 = 0xC667;

pub fn handles(id: u16) -> bool {
    matches!(
        id,
        ICC_PMR_EL1
            | ICC_IAR0_EL1
            | ICC_EOIR0_EL1
            | ICC_HPPIR0_EL1
            | ICC_AP0R0_EL1
            | ICC_SGI0R_EL1
            | ICC_BPR0_EL1
            | ICC_AP1R0_EL1
            | ICC_DIR_EL1
            | ICC_RPR_EL1
            | ICC_SGI1R_EL1
            | ICC_IAR1_EL1
            | ICC_EOIR1_EL1
            | ICC_HPPIR1_EL1
            | ICC_BPR1_EL1
            | ICC_CTLR_EL1
            | ICC_SRE_EL1
            | ICC_IGRPEN0_EL1
            | ICC_IGRPEN1_EL1
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Group {
    G0,
    G1,
}

impl Group {
    fn enabled(self, st: &GicState, vcpu: usize) -> bool {
        let ci = st.cpuif[vcpu];
        let (enable, local) = match self {
            Self::G0 => (GICD_CTLR_EN_GRP0, ci.igrpen0),
            Self::G1 => (GICD_CTLR_EN_GRP1NS, ci.igrpen1),
        };
        st.dist.ctlr & enable != 0 && local != 0 && st.redist[vcpu].awake()
    }

    fn priority(self, st: &GicState, vcpu: usize, prio: u8) -> u8 {
        let ci = st.cpuif[vcpu];
        // BPR0 encodes the last subpriority bit. BPR1 (NS) counts bits.
        let shift = match self {
            Self::G1 if ci.ctlr & 1 == 0 => ci.bpr1,
            _ => ci.bpr0 + 1,
        };
        prio & (0xffu16 << shift) as u8
    }

    fn apr(self, st: &mut GicState, vcpu: usize) -> &mut u32 {
        match self {
            Self::G0 => &mut st.cpuif[vcpu].ap0r0,
            Self::G1 => &mut st.cpuif[vcpu].ap1r0,
        }
    }
}

pub fn running_priority(st: &GicState, vcpu: usize) -> u8 {
    let apr = st.cpuif[vcpu].ap0r0 | st.cpuif[vcpu].ap1r0;
    if apr == 0 {
        0xff
    } else {
        (apr.trailing_zeros() as u8) << (8 - PRIORITY_BITS)
    }
}

fn lpi_priority(st: &GicState, vcpu: usize, intid: u32, mem: &dyn GuestMemory) -> Option<u8> {
    let red = &st.redist[vcpu];
    if red.ctlr & GICR_CTLR_ENABLE_LPIS == 0 || !(LPI_FIRST..MAX_LPI_EXCLUSIVE).contains(&intid) {
        return None;
    }
    let base = red.propbaser & 0x000F_FFFF_FFFF_F000;
    if base == 0 {
        return Some(0xa0);
    }
    let mut config = [0u8; 1];
    let gpa = base.checked_add(u64::from(intid - LPI_FIRST))?;
    mem.read_gpa(Gpa(gpa), &mut config).ok()?;
    if config[0] & 1 == 0 {
        return None;
    }
    let raw = config[0] & 0xfc;
    Some(if st.dist.ctlr & GICD_CTLR_DS != 0 {
        raw
    } else {
        (raw >> 1) | 0x80
    })
}

fn spi_target(router: u64, vcpus: usize) -> Option<usize> {
    if router & (1 << 31) != 0 {
        return Some(0);
    }
    let affinity = ((router & 0x00ff_ffff) | (((router >> 32) & 0xff) << 24)) as u32;
    affinity_to_vcpu(affinity).filter(|vcpu| *vcpu < vcpus)
}

fn any_pending(group: Group, st: &GicState, vcpu: usize) -> bool {
    let red = &st.redist[vcpu];
    if red.pending != 0 || red.line != 0 {
        return true;
    }
    if st.dist.pending.iter().any(|&word| word != 0) || st.dist.line.iter().any(|&word| word != 0) {
        return true;
    }
    group == Group::G1
        && st
            .lpis
            .values()
            .any(|lpi| lpi.pending && usize::from(lpi.target) == vcpu)
}

fn highest_pending(
    group: Group,
    st: &GicState,
    vcpu: usize,
    mem: &dyn GuestMemory,
) -> Option<(u32, u8)> {
    if !group.enabled(st, vcpu) || !any_pending(group, st, vcpu) {
        return None;
    }
    let red = &st.redist[vcpu];
    let running = running_priority(st, vcpu);
    let mut best: Option<(u32, u8)> = None;
    let mut consider = |intid: u32, prio: u8| {
        if prio >= st.cpuif[vcpu].pmr || group.priority(st, vcpu, prio) >= running {
            return;
        }
        if best.is_none_or(|(_, best_prio)| prio < best_prio) {
            best = Some((intid, prio));
        }
    };
    for intid in 0..32u32 {
        let bit = 1u32 << intid;
        if (red.group & bit != 0) == (group == Group::G1)
            && red.enable & bit != 0
            && red.active & bit == 0
            && red.effective_pending(intid)
        {
            consider(intid, red.priority[intid as usize]);
        }
    }
    for index in 0..SPI_COUNT {
        let intid = SPI_FIRST + index as u32;
        if bits_get(&st.dist.group, index) == (group == Group::G1)
            && bits_get(&st.dist.enable, index)
            && !bits_get(&st.dist.active, index)
            && st.dist.effective_pending(index)
            && spi_target(st.dist.router[index], st.redist.len()) == Some(vcpu)
        {
            consider(intid, st.dist.priority[index]);
        }
    }
    if group == Group::G0 {
        return best;
    }
    for (&intid, lpi) in &st.lpis {
        if lpi.pending
            && usize::from(lpi.target) == vcpu
            && let Some(prio) = lpi_priority(st, vcpu, intid, mem)
        {
            consider(intid, prio);
        }
    }
    best
}

pub fn pending_irq(st: &GicState, vcpu: usize, mem: &dyn GuestMemory) -> Option<u32> {
    highest_pending(Group::G1, st, vcpu, mem).map(|(intid, _)| intid)
}

pub fn pending_fiq(st: &GicState, vcpu: usize, mem: &dyn GuestMemory) -> Option<u32> {
    highest_pending(Group::G0, st, vcpu, mem).map(|(intid, _)| intid)
}

fn end_interrupt(st: &mut GicState, vcpu: usize, group: Group, intid: u32) {
    // EOIR drops the highest active priority of the acknowledged group.
    // Do not reconstruct it from priority registers the guest can rewrite.
    let red = &st.redist[vcpu];
    let active_g0 = if intid < SPI_FIRST {
        let bit = 1 << intid;
        if red.active & bit == 0 {
            return;
        }
        red.active_g0 & bit != 0
    } else if intid < NUM_INTID {
        let index = (intid - SPI_FIRST) as usize;
        if !bits_get(&st.dist.active, index) {
            return;
        }
        bits_get(&st.dist.active_g0, index)
    } else if st.lpis.contains_key(&intid) {
        false
    } else {
        return;
    };
    if active_g0 != (group == Group::G0) {
        return;
    }
    let apr = group.apr(st, vcpu);
    *apr &= apr.wrapping_sub(1);
    if st.cpuif[vcpu].ctlr & 2 == 0 {
        deactivate(st, vcpu, intid);
    }
}

pub fn acknowledge(st: &mut GicState, vcpu: usize, mem: &dyn GuestMemory) -> Result<u32, VmmError> {
    acknowledge_group(Group::G1, st, vcpu, mem)
}

fn acknowledge_group(
    group: Group,
    st: &mut GicState,
    vcpu: usize,
    mem: &dyn GuestMemory,
) -> Result<u32, VmmError> {
    let Some((intid, prio)) = highest_pending(group, st, vcpu, mem) else {
        return Ok(SPURIOUS);
    };
    let mut is_lpi = false;
    if intid < 32 {
        let bit = 1u32 << intid;
        st.redist[vcpu].pending &= !bit;
        st.redist[vcpu].set_active(bit, true);
    } else if (intid as usize) < NUM_INTID as usize {
        let index = (intid - SPI_FIRST) as usize;
        bits_set(&mut st.dist.pending, index, false);
        st.dist.set_active(index, true);
    } else if let Some(lpi) = st.lpis.get_mut(&intid) {
        lpi.pending = false;
        lpi.priority = prio;
        is_lpi = true;
    }
    if is_lpi {
        super::its_cmd::sync_lpi_pending_table(st, mem, intid, false)?;
    }
    let priority = group.priority(st, vcpu, prio);
    *group.apr(st, vcpu) |= 1u32 << (priority >> (8 - PRIORITY_BITS));
    Ok(intid)
}

pub fn deactivate(st: &mut GicState, vcpu: usize, intid: u32) {
    if intid < 32 {
        let bit = 1u32 << intid;
        st.redist[vcpu].set_active(bit, false);
    } else if (intid as usize) < NUM_INTID as usize {
        let index = (intid - SPI_FIRST) as usize;
        st.dist.set_active(index, false);
    }
}

fn send_sgi(group: Group, st: &mut GicState, from_vcpu: usize, value: u64) {
    let target_list = (value & 0xffff) as u32;
    let irq = ((value >> 24) & 0xf) as u32;
    let aff1 = ((value >> 16) & 0xff) as u32;
    let aff2 = ((value >> 32) & 0xff) as u32;
    let aff3 = ((value >> 48) & 0xff) as u32;
    let irm = (value >> 40) & 1 != 0;
    let aff = aff1 | (aff2 << 8) | (aff3 << 16);
    for (vcpu, red) in st.redist.iter_mut().enumerate() {
        let selected = if irm {
            vcpu != from_vcpu
        } else {
            let target = vcpu_affinity(vcpu);
            (target >> 8) == aff && target_list & (1u32 << (target & 0xf)) != 0
        };
        if selected && (red.group & (1 << irq) != 0) == (group == Group::G1) {
            red.pending |= 1u32 << (irq & 0xf);
        }
    }
}

pub fn read(
    st: &mut GicState,
    vcpu: usize,
    id: u16,
    mem: &dyn GuestMemory,
) -> Result<Option<u64>, VmmError> {
    if !handles(id) {
        return Ok(None);
    }
    let ci = st.cpuif[vcpu];
    let value = match id {
        ICC_SRE_EL1 => 0x7,
        ICC_PMR_EL1 => u64::from(ci.pmr),
        ICC_BPR1_EL1 => u64::from(ci.bpr1),
        ICC_BPR0_EL1 => u64::from(ci.bpr0),
        ICC_CTLR_EL1 => 0x8C00 | (ci.ctlr & 0x43),
        ICC_IGRPEN1_EL1 => u64::from(ci.igrpen1 & 1),
        ICC_IGRPEN0_EL1 => u64::from(ci.igrpen0),
        ICC_AP0R0_EL1 => u64::from(ci.ap0r0),
        ICC_HPPIR0_EL1 => u64::from(pending_fiq(st, vcpu, mem).unwrap_or(SPURIOUS)),
        ICC_IAR0_EL1 => u64::from(acknowledge_group(Group::G0, st, vcpu, mem)?),
        ICC_AP1R0_EL1 => u64::from(ci.ap1r0),
        ICC_RPR_EL1 => u64::from(running_priority(st, vcpu)),
        ICC_HPPIR1_EL1 => u64::from(pending_irq(st, vcpu, mem).unwrap_or(SPURIOUS)),
        ICC_IAR1_EL1 => u64::from(acknowledge(st, vcpu, mem)?),
        _ => 0,
    };
    Ok(Some(value))
}

pub fn write(st: &mut GicState, vcpu: usize, id: u16, value: u64) -> bool {
    if !handles(id) {
        return false;
    }
    match id {
        ICC_SRE_EL1 => {}
        ICC_PMR_EL1 => st.cpuif[vcpu].pmr = (value as u8) & 0xf8,
        ICC_BPR0_EL1 => st.cpuif[vcpu].bpr0 = ((value as u8) & 7).max(MIN_BPR_NS - 1),
        ICC_BPR1_EL1 => {
            let bpr = (value as u8) & 7;
            st.cpuif[vcpu].bpr1 = bpr.max(MIN_BPR_NS);
        }
        ICC_CTLR_EL1 => {
            let mask = 0x43;
            st.cpuif[vcpu].ctlr = (st.cpuif[vcpu].ctlr & !mask) | (value & mask);
        }
        ICC_IGRPEN1_EL1 => st.cpuif[vcpu].igrpen1 = (value & 1) as u8,
        ICC_IGRPEN0_EL1 => st.cpuif[vcpu].igrpen0 = (value & 1) as u8,
        ICC_AP0R0_EL1 => st.cpuif[vcpu].ap0r0 = value as u32,
        ICC_AP1R0_EL1 => st.cpuif[vcpu].ap1r0 = value as u32,
        ICC_EOIR0_EL1 | ICC_EOIR1_EL1 => {
            let group = if id == ICC_EOIR0_EL1 {
                Group::G0
            } else {
                Group::G1
            };
            end_interrupt(st, vcpu, group, (value & 0x00ff_ffff) as u32);
        }
        ICC_DIR_EL1 => {
            let intid = (value & 0x00ff_ffff) as u32;
            deactivate(st, vcpu, intid);
        }
        ICC_SGI0R_EL1 => send_sgi(Group::G0, st, vcpu, value),
        ICC_SGI1R_EL1 => send_sgi(Group::G1, st, vcpu, value),
        _ => {}
    }
    true
}
