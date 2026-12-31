//! GICv3 ITS command queue processing and MSI/LPI translation tables.
use super::its_ops::{clear_translation, move_all_collections, move_collection};
pub(super) use super::its_pending::sync_lpi_pending_table;
use super::its_pending::{sync_lpi_pending_table_for, valid_lpi};
use super::state::{
    CollectionEntry, DeviceEntry, GicState, ItEntry, LPI_IDBITS, LpiState, MAX_LPI_EXCLUSIVE,
};
use vmm_contracts::{Gpa, GuestMemory, VmmError};

const CMD_MAPD: u8 = 0x08;
const CMD_MAPC: u8 = 0x09;
const CMD_MAPTI: u8 = 0x0A;
const CMD_MAPI: u8 = 0x0B;
const CMD_INT: u8 = 0x03;
const CMD_CLEAR: u8 = 0x04;
const CMD_SYNC: u8 = 0x05;
const CMD_INV: u8 = 0x0C;
const CMD_INVALL: u8 = 0x0D;
const CMD_MOVI: u8 = 0x01;
const CMD_MOVALL: u8 = 0x0E;
const CMD_DISCARD: u8 = 0x0F;
const DIRECT_COLLECTION_BASE: u16 = 0xFF00;

fn table_entry_addr(baser: u64, index: u32) -> Option<u64> {
    if baser & (1 << 63) == 0 {
        return None;
    }
    let page_size: u64 = match (baser >> 8) & 3 {
        0 => 4096,
        1 => 16_384,
        _ => 65_536,
    };
    let num_pages = (baser & 0xff) + 1;
    let entry_size = ((baser >> 48) & 0x1f) + 1;
    let num_entries = num_pages.saturating_mul(page_size) / entry_size;
    if u64::from(index) >= num_entries {
        return None;
    }
    let base = if page_size == 65_536 {
        (baser & 0x0000_FFFF_FFFF_0000) | (((baser >> 12) & 0xf) << 48)
    } else {
        baser & 0x0000_FFFF_FFFF_F000
    };
    Some(base + u64::from(index) * entry_size)
}

fn write_u64_mem(mem: &dyn GuestMemory, gpa: u64, value: u64) -> Result<(), VmmError> {
    mem.write_gpa(Gpa(gpa), &value.to_le_bytes())
}

fn write_u32_mem(mem: &dyn GuestMemory, gpa: u64, value: u32) -> Result<(), VmmError> {
    mem.write_gpa(Gpa(gpa), &value.to_le_bytes())
}

fn resolve_vcpu(st: &GicState, ite: &ItEntry) -> Option<usize> {
    let cte = st.its.collections.get(&ite.icid)?;
    if !cte.valid {
        return None;
    }
    let vcpu = usize::from(cte.rdbase);
    (vcpu < st.redist.len()).then_some(vcpu)
}

pub(super) fn trigger_event(
    st: &mut GicState,
    mem: &dyn GuestMemory,
    device_id: u32,
    event_id: u32,
) -> Result<(), VmmError> {
    if !st.its.enabled() {
        return Ok(());
    }
    let Some(device) = st.its.devices.get(&device_id) else {
        return Ok(());
    };
    if !device.valid {
        return Ok(());
    }
    let Some(ite) = device.events.get(&event_id).copied() else {
        return Ok(());
    };
    if !ite.valid || !valid_lpi(ite.intid) {
        return Ok(());
    }
    let Some(vcpu) = resolve_vcpu(st, &ite) else {
        return Ok(());
    };
    let previous = st.lpis.get(&ite.intid).copied();
    {
        let entry = st.lpis.entry(ite.intid).or_insert(LpiState {
            pending: false,
            active: false,
            target: vcpu as u16,
            priority: 0xa0,
        });
        entry.pending = true;
        entry.target = vcpu as u16;
    }
    if let Err(err) = sync_lpi_pending_table_for(st, mem, ite.intid, vcpu as u16, true) {
        match previous {
            Some(prev) => {
                st.lpis.insert(ite.intid, prev);
            }
            None => {
                st.lpis.remove(&ite.intid);
            }
        }
        return Err(err);
    }
    Ok(())
}

fn map_device(st: &mut GicState, mem: &dyn GuestMemory, cmd0: u64, cmd1: u64, cmd2: u64) -> bool {
    let devid = (cmd0 >> 32) as u32;
    let size = (cmd1 & 0x1f) as u32;
    if size > LPI_IDBITS {
        return false;
    }
    let valid = cmd2 & (1 << 63) != 0;
    let itt_addr = cmd2 & 0x000F_FFFF_FFFF_FF00;
    let entry = DeviceEntry {
        valid,
        size,
        itt_addr,
        events: if valid {
            st.its
                .devices
                .get(&devid)
                .map(|d| d.events.clone())
                .unwrap_or_default()
        } else {
            Default::default()
        },
    };
    st.its.devices.insert(devid, entry);
    let Some(addr) = table_entry_addr(st.its.baser[0], devid) else {
        return true;
    };
    let dte = u64::from(valid) | (u64::from(size) << 1) | ((itt_addr >> 8) << 6);
    write_u64_mem(mem, addr, dte).is_ok()
}

fn map_collection(st: &mut GicState, mem: &dyn GuestMemory, word2: u64) -> bool {
    let icid = (word2 & 0xffff) as u16;
    let valid = word2 & (1 << 63) != 0;
    let rdbase = ((word2 >> 16) & 0xffff) as u16;
    if valid && usize::from(rdbase) >= st.redist.len() {
        return false;
    }
    st.its.collections.insert(
        icid,
        CollectionEntry {
            valid,
            rdbase: if valid { rdbase } else { 0 },
        },
    );
    let Some(addr) = table_entry_addr(st.its.baser[1], u32::from(icid)) else {
        return true;
    };
    let cte = u64::from(valid) | (u64::from(rdbase) << 1);
    write_u64_mem(mem, addr, cte).is_ok()
}

fn map_translation(
    st: &mut GicState,
    mem: &dyn GuestMemory,
    cmd0: u64,
    cmd1: u64,
    cmd2: u64,
    intid: u32,
) -> bool {
    let devid = (cmd0 >> 32) as u32;
    let eventid = (cmd1 & 0xffff_ffff) as u32;
    let icid = (cmd2 & 0xffff) as u16;
    let Some(device) = st.its.devices.get(&devid).cloned() else {
        return false;
    };
    if !device.valid || !valid_lpi(intid) || device.size > LPI_IDBITS {
        return false;
    }
    if eventid >= (1u32 << (device.size + 1)) {
        return false;
    }
    let Some(collection) = st.its.collections.get(&icid) else {
        return false;
    };
    if !collection.valid || usize::from(collection.rdbase) >= st.redist.len() {
        return false;
    }
    let ite = ItEntry {
        valid: true,
        intid,
        icid,
    };
    if let Some(dev) = st.its.devices.get_mut(&devid) {
        dev.events.insert(eventid, ite);
    }
    if device.itt_addr == 0 {
        return true;
    }
    let addr = device.itt_addr + u64::from(eventid) * 12;
    let itel = 1u64 | (1u64 << 1) | (u64::from(intid) << 2) | (u64::from(icid) << 32);
    write_u64_mem(mem, addr, itel).is_ok() && write_u32_mem(mem, addr + 8, 0x3ff).is_ok()
}

fn exec_command(st: &mut GicState, mem: &dyn GuestMemory, cmd: [u64; 4]) -> Result<bool, VmmError> {
    let opcode = (cmd[0] & 0xff) as u8;
    match opcode {
        CMD_MAPD => Ok(map_device(st, mem, cmd[0], cmd[1], cmd[2])),
        CMD_MAPC => Ok(map_collection(st, mem, cmd[2])),
        CMD_MAPTI => {
            let intid = ((cmd[1] >> 32) & 0xffff_ffff) as u32;
            Ok(map_translation(st, mem, cmd[0], cmd[1], cmd[2], intid))
        }
        CMD_MAPI => {
            let intid = (cmd[1] & 0xffff_ffff) as u32;
            Ok(map_translation(st, mem, cmd[0], cmd[1], cmd[2], intid))
        }
        CMD_INT => {
            let devid = (cmd[0] >> 32) as u32;
            let eventid = (cmd[1] & 0xffff_ffff) as u32;
            trigger_event(st, mem, devid, eventid)?;
            Ok(true)
        }
        CMD_CLEAR => clear_translation(st, mem, cmd[0], cmd[1], false),
        CMD_DISCARD => clear_translation(st, mem, cmd[0], cmd[1], true),
        CMD_MOVI => move_collection(st, mem, cmd[0], cmd[1], cmd[2]),
        CMD_MOVALL => move_all_collections(st, mem, cmd[2], cmd[3]),
        CMD_SYNC | CMD_INV | CMD_INVALL => Ok(true),
        _ => Ok(true),
    }
}

pub(super) fn process_cmdq(st: &mut GicState, mem: &dyn GuestMemory) -> Result<(), VmmError> {
    if !st.its.enabled() || st.its.cbaser & (1 << 63) == 0 {
        return Ok(());
    }
    let num_entries = ((st.its.cbaser & 0xff) + 1) * 4096 / 32;
    if num_entries == 0 {
        return Ok(());
    }
    let base = st.its.cbaser & 0x000F_FFFF_FFFF_F000;
    let wr = (st.its.cwriter >> 5) & 0x7fff;
    let mut rd = (st.its.creadr >> 5) & 0x7fff;
    if wr >= num_entries || rd >= num_entries {
        return Ok(());
    }
    while wr != rd {
        let mut raw = [0u8; 32];
        let gpa = base + rd * 32;
        if mem.read_gpa(Gpa(gpa), &mut raw).is_err() {
            st.its.creadr = (rd << 5) | 1;
            return Ok(());
        }
        let mut words = [0u64; 4];
        for (i, word) in words.iter_mut().enumerate() {
            let bytes = &raw[8 * i..8 * i + 8];
            *word = u64::from_le_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ]);
        }
        match exec_command(st, mem, words) {
            Ok(true) => {}
            Ok(false) => {
                st.its.creadr = (rd << 5) | 1;
                return Ok(());
            }
            Err(err) => {
                st.its.creadr = (rd << 5) | 1;
                return Err(err);
            }
        }
        rd = (rd + 1) % num_entries;
    }
    st.its.creadr = rd << 5;
    Ok(())
}

pub fn map_event(
    st: &mut GicState,
    device_id: u32,
    event_id: u32,
    lpi: u32,
    vcpu: u16,
) -> Result<(), VmmError> {
    if !valid_lpi(lpi) || event_id >= MAX_LPI_EXCLUSIVE || usize::from(vcpu) >= st.redist.len() {
        return Err(VmmError::InvalidConfig(
            "invalid LPI, event ID, or target vCPU".into(),
        ));
    }
    let icid = DIRECT_COLLECTION_BASE + vcpu;
    let ite = ItEntry {
        valid: true,
        intid: lpi,
        icid,
    };
    st.its.collections.insert(
        icid,
        CollectionEntry {
            valid: true,
            rdbase: vcpu,
        },
    );
    let device = st.its.devices.entry(device_id).or_default();
    device.valid = true;
    device.size = LPI_IDBITS;
    device.events.insert(event_id, ite);
    Ok(())
}

pub fn deliver_msi(
    st: &mut GicState,
    mem: &dyn GuestMemory,
    device_id: u32,
    event_id: u32,
) -> Result<(), VmmError> {
    trigger_event(st, mem, device_id, event_id)
}
