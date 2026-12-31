//! GICv3 Interrupt Translation Service (ITS): MMIO, command queue, and MSI-to-LPI mapping.
pub use super::its_cmd::{deliver_msi, map_event};
use super::its_cmd::{process_cmdq, trigger_event};
use super::state::{GITS_CTLR_ENABLED, GITS_CTLR_QUIESCENT, GicState};
use vmm_contracts::{BusAccessResult, GuestMemory};

pub const ITS_SIZE: u64 = 0x2_0000;
pub const GITS_TRANSLATER: u64 = 0x0040;
pub const GITS_TRANSLATER_OFFSET: u64 = 0x1_0040;

const GITS_CTLR: u64 = 0x0000;
const GITS_IIDR: u64 = 0x0004;
const GITS_TYPER: u64 = 0x0008;
const GITS_CBASER: u64 = 0x0080;
const GITS_CBASER_HI: u64 = 0x0084;
const GITS_CWRITER: u64 = 0x0088;
const GITS_CWRITER_HI: u64 = 0x008C;
const GITS_CREADR: u64 = 0x0090;
const GITS_CREADR_HI: u64 = 0x0094;
const GITS_BASER: u64 = 0x0100;
const GITS_IDREGS: u64 = 0xFFD0;

fn read_qword(st: &GicState, offset: u64) -> u64 {
    match offset {
        GITS_TYPER => st.its.typer(),
        GITS_CBASER => st.its.cbaser,
        GITS_CWRITER => st.its.cwriter,
        GITS_CREADR => st.its.creadr,
        _ if (GITS_BASER..GITS_BASER + 0x40).contains(&offset) => {
            st.its.baser[((offset - GITS_BASER) / 8) as usize]
        }
        _ => 0,
    }
}

fn read_dword(st: &GicState, offset: u64) -> u32 {
    match offset {
        GITS_CTLR => st.its.ctlr,
        GITS_IIDR => (3 << 12) | 0x43B,
        _ if offset >= GITS_IDREGS => super::state::idreg(offset, 0x94),
        _ => (read_qword(st, offset & !7) >> (32 * ((offset >> 2) & 1))) as u32,
    }
}

fn read_u64(st: &GicState, offset: u64, data: &mut [u8]) -> BusAccessResult {
    let value = read_qword(st, offset);
    data.copy_from_slice(&value.to_le_bytes()[..data.len()]);
    BusAccessResult::Handled
}

pub fn read(st: &GicState, offset: u64, data: &mut [u8]) -> BusAccessResult {
    let len = data.len();
    if !matches!(len, 1 | 2 | 4 | 8)
        || offset
            .checked_add(len as u64)
            .is_none_or(|end| end > ITS_SIZE)
        || !offset.is_multiple_of(len as u64)
    {
        return BusAccessResult::Fault;
    }
    if offset >= 0x1_0000 {
        data.fill(0);
        return BusAccessResult::Handled;
    }
    if len == 8 {
        return read_u64(st, offset, data);
    }
    if len == 4 {
        let value = read_dword(st, offset);
        data.copy_from_slice(&value.to_le_bytes());
        return BusAccessResult::Handled;
    }
    let word = read_dword(st, offset & !3).to_le_bytes();
    let start = (offset & 3) as usize;
    data.copy_from_slice(&word[start..start + len]);
    BusAccessResult::Handled
}

fn write_qword(
    st: &mut GicState,
    mem: &dyn GuestMemory,
    offset: u64,
    value: u64,
) -> BusAccessResult {
    match offset {
        GITS_CTLR => {
            if value & u64::from(GITS_CTLR_ENABLED) != 0 {
                st.its.ctlr = GITS_CTLR_ENABLED;
                if process_cmdq(st, mem).is_err() {
                    return BusAccessResult::Fault;
                }
            } else {
                st.its.ctlr = GITS_CTLR_QUIESCENT;
            }
        }
        GITS_CBASER if !st.its.enabled() => {
            st.its.cbaser = value;
            st.its.creadr = 0;
        }
        GITS_CWRITER => {
            st.its.cwriter = value & !1;
            if process_cmdq(st, mem).is_err() {
                return BusAccessResult::Fault;
            }
        }
        GITS_CREADR => {}
        _ if (GITS_BASER..GITS_BASER + 0x40).contains(&offset) && !st.its.enabled() => {
            let index = ((offset - GITS_BASER) / 8) as usize;
            let ro = (0x1fu64 << 48) | (0x7u64 << 56);
            let old = st.its.baser[index];
            st.its.baser[index] = (old & ro) | (value & !ro);
        }
        _ => {}
    }
    BusAccessResult::Handled
}

fn write_dword(
    st: &mut GicState,
    mem: &dyn GuestMemory,
    offset: u64,
    value: u32,
) -> BusAccessResult {
    match offset {
        GITS_CTLR => {
            if value & GITS_CTLR_ENABLED != 0 {
                st.its.ctlr = GITS_CTLR_ENABLED;
                if process_cmdq(st, mem).is_err() {
                    return BusAccessResult::Fault;
                }
            } else {
                st.its.ctlr = GITS_CTLR_QUIESCENT;
            }
            BusAccessResult::Handled
        }
        GITS_CBASER if !st.its.enabled() => {
            st.its.cbaser = (st.its.cbaser & !u64::from(u32::MAX)) | u64::from(value);
            st.its.creadr = 0;
            BusAccessResult::Handled
        }
        GITS_CBASER_HI if !st.its.enabled() => {
            st.its.cbaser = (st.its.cbaser & u64::from(u32::MAX)) | (u64::from(value) << 32);
            BusAccessResult::Handled
        }
        GITS_CWRITER => {
            st.its.cwriter = (st.its.cwriter & !u64::from(u32::MAX)) | u64::from(value & !1);
            if process_cmdq(st, mem).is_err() {
                return BusAccessResult::Fault;
            }
            BusAccessResult::Handled
        }
        GITS_CWRITER_HI => {
            st.its.cwriter = (st.its.cwriter & u64::from(u32::MAX)) | (u64::from(value) << 32);
            if process_cmdq(st, mem).is_err() {
                return BusAccessResult::Fault;
            }
            BusAccessResult::Handled
        }
        GITS_CREADR | GITS_CREADR_HI => BusAccessResult::Handled,
        _ if (GITS_BASER..GITS_BASER + 0x40).contains(&offset) && !st.its.enabled() => {
            let index = ((offset - GITS_BASER) / 8) as usize;
            let ro = (0x1fu64 << 48) | (0x7u64 << 56);
            let old = st.its.baser[index];
            let shift = if offset & 4 == 0 { 0 } else { 32 };
            let mask = u64::from(u32::MAX) << shift;
            let merged = (old & !mask) | (u64::from(value) << shift);
            st.its.baser[index] = (old & ro) | (merged & !ro);
            BusAccessResult::Handled
        }
        _ => BusAccessResult::Handled,
    }
}

pub fn write(
    st: &mut GicState,
    mem: &dyn GuestMemory,
    offset: u64,
    data: &[u8],
) -> BusAccessResult {
    let len = data.len();
    if !matches!(len, 1 | 2 | 4 | 8)
        || offset
            .checked_add(len as u64)
            .is_none_or(|end| end > ITS_SIZE)
        || !offset.is_multiple_of(len as u64)
    {
        return BusAccessResult::Fault;
    }
    if offset == GITS_TRANSLATER_OFFSET || offset == GITS_TRANSLATER {
        if len != 4 {
            return BusAccessResult::Fault;
        }
        let event_id = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        if trigger_event(st, mem, 0, event_id).is_err() {
            return BusAccessResult::Fault;
        }
        return BusAccessResult::Handled;
    }
    if offset >= 0x1_0000 {
        return BusAccessResult::Handled;
    }
    if len == 8 {
        let value = u64::from_le_bytes([
            data[0], data[1], data[2], data[3], data[4], data[5], data[6], data[7],
        ]);
        return write_qword(st, mem, offset, value);
    }
    if len == 4 {
        let value = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        return write_dword(st, mem, offset, value);
    }
    // Byte/halfword writes are only meaningful for the low bits of a register.
    let mut word = [0u8; 4];
    let start = (offset & 3) as usize;
    word[start..start + len].copy_from_slice(data);
    let value = u32::from_le_bytes(word);
    write_dword(st, mem, offset & !3, value)
}
