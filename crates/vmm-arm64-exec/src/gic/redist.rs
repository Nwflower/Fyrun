//! GICv3 Redistributor (GICR) MMIO register file: RD_base + SGI_base per vCPU.
use super::state::{
    GICR_CTLR_ENABLE_LPIS, GICR_TYPER_COMMON_LPI_AFF, GICR_TYPER_LAST, GICR_TYPER_PLPIS,
    GICR_WAKER_CHILDREN_ASLEEP, GICR_WAKER_PROCESSOR_SLEEP, GicState, RedistState, vcpu_affinity,
};
use vmm_contracts::BusAccessResult;

pub const GICR_FRAME_SIZE: u64 = 0x2_0000;
const SGI_BASE: u64 = 0x1_0000;

const GICR_CTLR: u64 = 0x0000;
const GICR_IIDR: u64 = 0x0004;
const GICR_TYPER: u64 = 0x0008;
const GICR_TYPER_HI: u64 = 0x000C;
const GICR_STATUSR: u64 = 0x0010;
const GICR_WAKER: u64 = 0x0014;
const GICR_PROPBASER: u64 = 0x0070;
const GICR_PROPBASER_HI: u64 = 0x0074;
const GICR_PENDBASER: u64 = 0x0078;
const GICR_PENDBASER_HI: u64 = 0x007C;
const GICR_IDREGS: u64 = 0xFFD0;

const GICR_IGROUPR0: u64 = 0x0080;
const GICR_ISENABLER0: u64 = 0x0100;
const GICR_ICENABLER0: u64 = 0x0180;
const GICR_ISPENDR0: u64 = 0x0200;
const GICR_ICPENDR0: u64 = 0x0280;
const GICR_ISACTIVER0: u64 = 0x0300;
const GICR_ICACTIVER0: u64 = 0x0380;
const GICR_IPRIORITYR: u64 = 0x0400;
const GICR_ICFGR0: u64 = 0x0C00;
const GICR_ICFGR1: u64 = 0x0C04;
const GICR_IGRPMODR0: u64 = 0x0D00;
const GICR_NSACR: u64 = 0x0E00;
const GICR_INMIR0: u64 = 0x0F80;

fn typer(vcpu: usize, last: bool) -> u64 {
    let mut value = GICR_TYPER_PLPIS | GICR_TYPER_COMMON_LPI_AFF;
    if last {
        value |= GICR_TYPER_LAST;
    }
    value | ((vcpu as u64 & 0xffff) << 8) | (u64::from(vcpu_affinity(vcpu)) << 32)
}

fn read_rd_dword(redist: &RedistState, vcpu: usize, last: bool, offset: u64) -> u32 {
    match offset {
        GICR_CTLR => redist.ctlr,
        GICR_IIDR => (3 << 12) | 0x43B,
        GICR_TYPER => typer(vcpu, last) as u32,
        GICR_TYPER_HI => (typer(vcpu, last) >> 32) as u32,
        GICR_STATUSR => 0,
        GICR_WAKER => redist.waker,
        GICR_PROPBASER => redist.propbaser as u32,
        GICR_PROPBASER_HI => (redist.propbaser >> 32) as u32,
        GICR_PENDBASER => redist.pendbaser as u32,
        GICR_PENDBASER_HI => (redist.pendbaser >> 32) as u32,
        _ if offset >= GICR_IDREGS => super::state::idreg(offset, 0x93),
        _ => 0,
    }
}

fn write_rd_dword(redist: &mut RedistState, offset: u64, value: u32) {
    match offset {
        GICR_CTLR => {
            redist.ctlr = if value & GICR_CTLR_ENABLE_LPIS != 0 {
                GICR_CTLR_ENABLE_LPIS
            } else {
                0
            };
        }
        GICR_WAKER => {
            let sleep = value & GICR_WAKER_PROCESSOR_SLEEP;
            redist.waker = if sleep != 0 {
                GICR_WAKER_PROCESSOR_SLEEP | GICR_WAKER_CHILDREN_ASLEEP
            } else {
                0
            };
        }
        GICR_PROPBASER => {
            redist.propbaser = (redist.propbaser & !u64::from(u32::MAX)) | u64::from(value);
        }
        GICR_PROPBASER_HI => {
            redist.propbaser = (redist.propbaser & u64::from(u32::MAX)) | (u64::from(value) << 32);
        }
        GICR_PENDBASER => {
            redist.pendbaser = (redist.pendbaser & !u64::from(u32::MAX)) | u64::from(value);
        }
        GICR_PENDBASER_HI => {
            redist.pendbaser = (redist.pendbaser & u64::from(u32::MAX)) | (u64::from(value) << 32);
        }
        _ => {}
    }
}

fn read_sgi_dword(redist: &RedistState, offset: u64) -> u32 {
    match offset {
        GICR_IGROUPR0 => redist.group,
        GICR_ISENABLER0 | GICR_ICENABLER0 => redist.enable,
        GICR_ISPENDR0 | GICR_ICPENDR0 => {
            let mut out = 0u32;
            for intid in 0..32u32 {
                if redist.effective_pending(intid) {
                    out |= 1 << intid;
                }
            }
            out
        }
        GICR_ISACTIVER0 | GICR_ICACTIVER0 => redist.active,
        GICR_ICFGR0 => redist.config[0],
        GICR_ICFGR1 => redist.config[1],
        GICR_IGRPMODR0 | GICR_NSACR | GICR_INMIR0 => 0,
        _ if (GICR_IPRIORITYR..GICR_IPRIORITYR + 0x20).contains(&offset) => {
            let first = (offset - GICR_IPRIORITYR) as usize;
            let mut word = 0u32;
            for i in 0..4 {
                word |= u32::from(redist.priority[first + i]) << (8 * i);
            }
            word
        }
        _ => 0,
    }
}

fn write_sgi_dword(redist: &mut RedistState, offset: u64, value: u32) {
    match offset {
        GICR_IGROUPR0 => redist.group = value,
        GICR_ISENABLER0 => redist.enable |= value,
        GICR_ICENABLER0 => redist.enable &= !value,
        GICR_ISPENDR0 => redist.pending |= value,
        GICR_ICPENDR0 => redist.pending &= !value,
        GICR_ISACTIVER0 => redist.set_active(value, true),
        GICR_ICACTIVER0 => redist.set_active(value, false),
        GICR_ICFGR0 => redist.config[0] = value,
        GICR_ICFGR1 => redist.config[1] = value,
        _ if (GICR_IPRIORITYR..GICR_IPRIORITYR + 0x20).contains(&offset) => {
            let first = (offset - GICR_IPRIORITYR) as usize;
            for i in 0..4usize {
                redist.priority[first + i] = (value >> (8 * i)) as u8;
            }
        }
        _ => {}
    }
}

fn read_frame(st: &mut GicState, vcpu: usize, offset: u64, data: &mut [u8]) -> BusAccessResult {
    let last = vcpu + 1 == st.redist.len();
    let len = data.len();
    if len == 8 {
        let low = read_frame(st, vcpu, offset, &mut data[..4]);
        if low != BusAccessResult::Handled {
            return low;
        }
        return read_frame(st, vcpu, offset + 4, &mut data[4..]);
    }
    if len == 1 || len == 2 {
        let prio_start = SGI_BASE + GICR_IPRIORITYR;
        if offset >= prio_start && offset + len as u64 <= prio_start + 0x20 {
            let base = offset & !3;
            let word = read_sgi_dword(&st.redist[vcpu], base - SGI_BASE).to_le_bytes();
            let start = (offset & 3) as usize;
            data.copy_from_slice(&word[start..start + len]);
            return BusAccessResult::Handled;
        }
        return BusAccessResult::Fault;
    }
    if len != 4 {
        return BusAccessResult::Fault;
    }
    let word = if offset < SGI_BASE {
        read_rd_dword(&st.redist[vcpu], vcpu, last, offset)
    } else {
        read_sgi_dword(&st.redist[vcpu], offset - SGI_BASE)
    };
    data.copy_from_slice(&word.to_le_bytes());
    BusAccessResult::Handled
}

fn write_frame(st: &mut GicState, vcpu: usize, offset: u64, data: &[u8]) -> BusAccessResult {
    let len = data.len();
    if len == 8 {
        let low = write_frame(st, vcpu, offset, &data[..4]);
        if low != BusAccessResult::Handled {
            return low;
        }
        return write_frame(st, vcpu, offset + 4, &data[4..]);
    }
    if len == 1 || len == 2 {
        let prio_start = SGI_BASE + GICR_IPRIORITYR;
        if offset >= prio_start && offset + len as u64 <= prio_start + 0x20 {
            let first = (offset - prio_start) as usize;
            for (i, byte) in data.iter().enumerate() {
                st.redist[vcpu].priority[first + i] = *byte;
            }
            return BusAccessResult::Handled;
        }
        return BusAccessResult::Fault;
    }
    if len != 4 {
        return BusAccessResult::Fault;
    }
    let value = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    if offset < SGI_BASE {
        write_rd_dword(&mut st.redist[vcpu], offset, value);
    } else {
        write_sgi_dword(&mut st.redist[vcpu], offset - SGI_BASE, value);
    }
    BusAccessResult::Handled
}

pub fn read(st: &mut GicState, offset: u64, data: &mut [u8]) -> BusAccessResult {
    let len = data.len();
    let vcpus = st.redist.len() as u64;
    if !matches!(len, 1 | 2 | 4 | 8)
        || offset
            .checked_add(len as u64)
            .is_none_or(|end| end > vcpus * GICR_FRAME_SIZE)
        || !offset.is_multiple_of(len as u64)
    {
        return BusAccessResult::Fault;
    }
    let vcpu = (offset / GICR_FRAME_SIZE) as usize;
    let within = offset % GICR_FRAME_SIZE;
    read_frame(st, vcpu, within, data)
}

pub fn write(st: &mut GicState, offset: u64, data: &[u8]) -> BusAccessResult {
    let len = data.len();
    let vcpus = st.redist.len() as u64;
    if !matches!(len, 1 | 2 | 4 | 8)
        || offset
            .checked_add(len as u64)
            .is_none_or(|end| end > vcpus * GICR_FRAME_SIZE)
        || !offset.is_multiple_of(len as u64)
    {
        return BusAccessResult::Fault;
    }
    let vcpu = (offset / GICR_FRAME_SIZE) as usize;
    let within = offset % GICR_FRAME_SIZE;
    write_frame(st, vcpu, within, data)
}
