//! GICv3 Distributor (GICD) MMIO register file.
use super::state::{
    DistState, GICD_CTLR_ARE_NS, GICD_CTLR_ARE_S, GICD_CTLR_DS, GICD_CTLR_EN_GRP0,
    GICD_CTLR_EN_GRP1NS, GicState, NUM_INTID, SPI_COUNT, SPI_FIRST, bits_get, bits_set,
};
use vmm_contracts::BusAccessResult;

const GICD_CTLR: u64 = 0x0000;
const GICD_TYPER: u64 = 0x0004;
const GICD_IIDR: u64 = 0x0008;
const GICD_TYPER2: u64 = 0x000C;
const GICD_STATUSR: u64 = 0x0010;
const GICD_IGROUPR: u64 = 0x0080;
const GICD_ISENABLER: u64 = 0x0100;
const GICD_ICENABLER: u64 = 0x0180;
const GICD_ISPENDR: u64 = 0x0200;
const GICD_ICPENDR: u64 = 0x0280;
const GICD_ISACTIVER: u64 = 0x0300;
const GICD_ICACTIVER: u64 = 0x0380;
const GICD_IPRIORITYR: u64 = 0x0400;
const GICD_ICFGR: u64 = 0x0C00;
const GICD_IROUTER: u64 = 0x6000;
const GICD_IDREGS: u64 = 0xFFD0;

fn spi_pending(dist: &DistState, index: usize) -> bool {
    dist.effective_pending(index)
}

fn set_spi_pending(dist: &mut DistState, index: usize, value: bool) {
    bits_set(&mut dist.pending, index, value);
}

fn idreg_value(offset: u64) -> u32 {
    super::state::idreg(offset, 0x92)
}

fn read_dword(st: &mut GicState, offset: u64) -> u32 {
    match offset {
        GICD_CTLR => st.dist.ctlr,
        GICD_TYPER => {
            let itlines = (NUM_INTID.div_ceil(32) - 1) & 0x1F;
            itlines | (0xF << 19) | (1 << 10) | (1 << 17) | (1 << 24) | (1 << 25)
        }
        GICD_IIDR => (3 << 12) | 0x43B,
        GICD_TYPER2 | GICD_STATUSR => 0,
        _ if (GICD_IGROUPR..GICD_IGROUPR + 0x80).contains(&offset) => {
            bitmap_read(&st.dist.group, (offset - GICD_IGROUPR) / 4)
        }
        _ if (GICD_ISENABLER..GICD_ISENABLER + 0x80).contains(&offset) => {
            bitmap_read(&st.dist.enable, (offset - GICD_ISENABLER) / 4)
        }
        _ if (GICD_ICENABLER..GICD_ICENABLER + 0x80).contains(&offset) => {
            bitmap_read(&st.dist.enable, (offset - GICD_ICENABLER) / 4)
        }
        _ if (GICD_ISPENDR..GICD_ISPENDR + 0x80).contains(&offset) => {
            bitmap_pending_read(&st.dist, (offset - GICD_ISPENDR) / 4)
        }
        _ if (GICD_ICPENDR..GICD_ICPENDR + 0x80).contains(&offset) => {
            bitmap_pending_read(&st.dist, (offset - GICD_ICPENDR) / 4)
        }
        _ if (GICD_ISACTIVER..GICD_ISACTIVER + 0x80).contains(&offset) => {
            bitmap_read(&st.dist.active, (offset - GICD_ISACTIVER) / 4)
        }
        _ if (GICD_ICACTIVER..GICD_ICACTIVER + 0x80).contains(&offset) => {
            bitmap_read(&st.dist.active, (offset - GICD_ICACTIVER) / 4)
        }
        _ if (GICD_IPRIORITYR..GICD_IPRIORITYR + 0x400).contains(&offset) => {
            let first = (offset - GICD_IPRIORITYR) as usize;
            let mut word = 0u32;
            for i in 0..4 {
                let intid = first + i;
                let byte = if (SPI_FIRST as usize..NUM_INTID as usize).contains(&intid) {
                    st.dist.priority[intid - SPI_FIRST as usize]
                } else {
                    0
                };
                word |= u32::from(byte) << (8 * i);
            }
            word
        }
        _ if (GICD_ICFGR..GICD_ICFGR + 0x100).contains(&offset) => {
            let word_index = (offset - GICD_ICFGR) / 4;
            let first_intid = (word_index * 16) as u32;
            let mut word = 0u32;
            for i in 0..16u32 {
                let intid = first_intid + i;
                if intid >= SPI_FIRST && (intid as usize) < NUM_INTID as usize {
                    let edge = st.dist.edge[intid as usize - SPI_FIRST as usize] != 0;
                    if edge {
                        word |= 2 << (2 * i);
                    }
                }
            }
            word
        }
        _ if offset >= GICD_IDREGS => idreg_value(offset),
        _ => 0,
    }
}

fn bitmap_read(bits: &[u64; super::state::SPI_WORDS], word_index: u64) -> u32 {
    if word_index == 0 || word_index > 31 {
        return 0;
    }
    let first = ((word_index - 1) * 32) as usize;
    let mut out = 0u32;
    for bit in 0..32usize {
        let index = first + bit;
        if index < SPI_COUNT && bits_get(bits, index) {
            out |= 1 << bit;
        }
    }
    out
}

fn bitmap_pending_read(dist: &DistState, word_index: u64) -> u32 {
    if word_index == 0 || word_index > 31 {
        return 0;
    }
    let first = ((word_index - 1) * 32) as usize;
    let mut out = 0u32;
    for bit in 0..32usize {
        let index = first + bit;
        if index < SPI_COUNT && spi_pending(dist, index) {
            out |= 1 << bit;
        }
    }
    out
}

fn write_bitmap(bits: &mut [u64; super::state::SPI_WORDS], word_index: u64, value: u32, set: bool) {
    if word_index == 0 || word_index > 31 {
        return;
    }
    let first = ((word_index - 1) * 32) as usize;
    for bit in 0..32usize {
        if value & (1 << bit) != 0 {
            let index = first + bit;
            if index < SPI_COUNT {
                bits_set(bits, index, set);
            }
        }
    }
}

fn assign_bitmap(bits: &mut [u64; super::state::SPI_WORDS], word_index: u64, value: u32) {
    if word_index == 0 || word_index > 31 {
        return;
    }
    let first = ((word_index - 1) * 32) as usize;
    for bit in 0..32usize {
        let index = first + bit;
        if index < SPI_COUNT {
            bits_set(bits, index, value & (1 << bit) != 0);
        }
    }
}

fn write_pending(dist: &mut DistState, word_index: u64, value: u32, set: bool) {
    if word_index == 0 || word_index > 31 {
        return;
    }
    let first = ((word_index - 1) * 32) as usize;
    for bit in 0..32usize {
        if value & (1 << bit) != 0 {
            let index = first + bit;
            if index < SPI_COUNT {
                set_spi_pending(dist, index, set);
            }
        }
    }
}

fn irouter_index(rel: u64) -> Option<(usize, u32)> {
    let intid = (rel / 8) as u32;
    if !(SPI_FIRST..NUM_INTID).contains(&intid) {
        return None;
    }
    let index = (intid - SPI_FIRST) as usize;
    (index < SPI_COUNT).then_some((index, (rel % 8) as u32 * 8))
}

fn read_irouter(st: &GicState, offset: u64, data: &mut [u8]) -> BusAccessResult {
    let Some((index, shift)) = irouter_index(offset - GICD_IROUTER) else {
        data.fill(0);
        return BusAccessResult::Handled;
    };
    let value = st.dist.router[index];
    let bytes = (value >> shift).to_le_bytes();
    data.copy_from_slice(&bytes[..data.len()]);
    BusAccessResult::Handled
}

fn write_irouter(st: &mut GicState, offset: u64, data: &[u8]) -> BusAccessResult {
    let Some((index, shift)) = irouter_index(offset - GICD_IROUTER) else {
        return BusAccessResult::Handled;
    };
    let mask = if data.len() == 8 {
        u64::MAX
    } else {
        u64::from(u32::MAX) << shift
    };
    let mut raw = [0u8; 8];
    raw[..data.len()].copy_from_slice(data);
    let value = u64::from_le_bytes(raw) << shift;
    st.dist.router[index] = (st.dist.router[index] & !mask) | (value & mask);
    BusAccessResult::Handled
}

pub fn read(st: &mut GicState, offset: u64, data: &mut [u8]) -> BusAccessResult {
    let len = data.len();
    if !matches!(len, 1 | 2 | 4 | 8)
        || offset
            .checked_add(len as u64)
            .is_none_or(|end| end > 0x1_0000)
        || !offset.is_multiple_of(len as u64)
    {
        return BusAccessResult::Fault;
    }
    if (GICD_IROUTER..GICD_IROUTER + u64::from(NUM_INTID) * 8).contains(&offset) {
        return read_irouter(st, offset, data);
    }
    if len == 1 || len == 2 {
        if (GICD_IPRIORITYR..GICD_IPRIORITYR + 0x400).contains(&offset) {
            let base = offset & !3;
            let word = read_dword(st, base).to_le_bytes();
            let start = (offset & 3) as usize;
            data.copy_from_slice(&word[start..start + len]);
            return BusAccessResult::Handled;
        }
        return BusAccessResult::Fault;
    }
    if len == 8 {
        let low = read_dword(st, offset);
        let high = read_dword(st, offset + 4);
        data[..4].copy_from_slice(&low.to_le_bytes());
        data[4..].copy_from_slice(&high.to_le_bytes());
        return BusAccessResult::Handled;
    }
    let value = read_dword(st, offset);
    data.copy_from_slice(&value.to_le_bytes());
    BusAccessResult::Handled
}

pub fn write(st: &mut GicState, offset: u64, data: &[u8]) -> BusAccessResult {
    let len = data.len();
    if !matches!(len, 1 | 2 | 4 | 8)
        || offset
            .checked_add(len as u64)
            .is_none_or(|end| end > 0x1_0000)
        || !offset.is_multiple_of(len as u64)
    {
        return BusAccessResult::Fault;
    }
    if (GICD_IROUTER..GICD_IROUTER + u64::from(NUM_INTID) * 8).contains(&offset) {
        if len != 4 && len != 8 {
            return BusAccessResult::Fault;
        }
        return write_irouter(st, offset, data);
    }
    if len == 8 {
        let low = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        let high = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
        let a = write_dword(st, offset, low);
        let b = write_dword(st, offset + 4, high);
        return if a == BusAccessResult::Handled { b } else { a };
    }
    if len != 4 {
        if (GICD_IPRIORITYR..GICD_IPRIORITYR + 0x400).contains(&offset) {
            for (i, byte) in data.iter().enumerate() {
                let intid = (offset - GICD_IPRIORITYR) as usize + i;
                if (SPI_FIRST as usize..NUM_INTID as usize).contains(&intid) {
                    st.dist.priority[intid - SPI_FIRST as usize] = *byte;
                }
            }
            return BusAccessResult::Handled;
        }
        return BusAccessResult::Fault;
    }
    let value = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    write_dword(st, offset, value)
}

fn write_dword(st: &mut GicState, offset: u64, value: u32) -> BusAccessResult {
    match offset {
        GICD_CTLR => {
            let writable = GICD_CTLR_EN_GRP0 | GICD_CTLR_EN_GRP1NS | 0x4 | GICD_CTLR_DS | 0x80;
            let mut next = (st.dist.ctlr & !writable) | (value & writable);
            next |= GICD_CTLR_ARE_S | GICD_CTLR_ARE_NS;
            st.dist.ctlr = next;
        }
        _ if (GICD_IGROUPR..GICD_IGROUPR + 0x80).contains(&offset) => {
            assign_bitmap(&mut st.dist.group, (offset - GICD_IGROUPR) / 4, value);
        }
        _ if (GICD_ISENABLER..GICD_ISENABLER + 0x80).contains(&offset) => {
            write_bitmap(
                &mut st.dist.enable,
                (offset - GICD_ISENABLER) / 4,
                value,
                true,
            );
        }
        _ if (GICD_ICENABLER..GICD_ICENABLER + 0x80).contains(&offset) => {
            write_bitmap(
                &mut st.dist.enable,
                (offset - GICD_ICENABLER) / 4,
                value,
                false,
            );
        }
        _ if (GICD_ISPENDR..GICD_ISPENDR + 0x80).contains(&offset) => {
            write_pending(&mut st.dist, (offset - GICD_ISPENDR) / 4, value, true);
        }
        _ if (GICD_ICPENDR..GICD_ICPENDR + 0x80).contains(&offset) => {
            write_pending(&mut st.dist, (offset - GICD_ICPENDR) / 4, value, false);
        }
        _ if (GICD_ISACTIVER..GICD_ICACTIVER + 0x80).contains(&offset) => {
            let active = offset < GICD_ICACTIVER;
            let word = ((offset & 0x7f) / 4) as usize;
            for bit in 0..32 {
                let intid = word * 32 + bit;
                if (SPI_FIRST as usize..NUM_INTID as usize).contains(&intid)
                    && value & (1 << bit) != 0
                {
                    st.dist.set_active(intid - SPI_FIRST as usize, active);
                }
            }
        }
        _ if (GICD_IPRIORITYR..GICD_IPRIORITYR + 0x400).contains(&offset) => {
            let first = (offset - GICD_IPRIORITYR) as usize;
            for i in 0..4usize {
                let intid = first + i;
                if (SPI_FIRST as usize..NUM_INTID as usize).contains(&intid) {
                    st.dist.priority[intid - SPI_FIRST as usize] = (value >> (8 * i)) as u8;
                }
            }
        }
        _ if (GICD_ICFGR..GICD_ICFGR + 0x100).contains(&offset) => {
            let word_index = (offset - GICD_ICFGR) / 4;
            let first_intid = (word_index * 16) as u32;
            for i in 0..16u32 {
                let intid = first_intid + i;
                if intid >= SPI_FIRST && (intid as usize) < NUM_INTID as usize {
                    let bits = (value >> (2 * i)) & 3;
                    st.dist.edge[intid as usize - SPI_FIRST as usize] = u8::from(bits & 2 != 0);
                }
            }
        }
        _ => {}
    }
    BusAccessResult::Handled
}
