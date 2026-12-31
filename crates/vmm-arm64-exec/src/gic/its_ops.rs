//! Transactional GICv3 ITS CLEAR/DISCARD/MOVI/MOVALL operations.
use super::its_pending::{finish_with_rollback, merge_rollback, sync_lpi_pending_table_for};
use super::state::{GicState, ItEntry};
use vmm_contracts::{Gpa, GuestMemory, VmmError};

fn read_itt_raw(mem: &dyn GuestMemory, itt_addr: u64, eventid: u32) -> Result<[u8; 12], VmmError> {
    if itt_addr == 0 {
        return Ok([0u8; 12]);
    }
    let addr = itt_addr + u64::from(eventid) * 12;
    let mut bytes = [0u8; 12];
    mem.read_gpa(Gpa(addr), &mut bytes)?;
    Ok(bytes)
}

fn write_itt_raw(
    mem: &dyn GuestMemory,
    itt_addr: u64,
    eventid: u32,
    bytes: &[u8; 12],
) -> Result<(), VmmError> {
    if itt_addr == 0 {
        return Ok(());
    }
    let addr = itt_addr + u64::from(eventid) * 12;
    mem.write_gpa(Gpa(addr), bytes)
}

fn write_itt_entry(
    mem: &dyn GuestMemory,
    itt_addr: u64,
    eventid: u32,
    ite: &ItEntry,
) -> Result<(), VmmError> {
    if itt_addr == 0 {
        return Ok(());
    }
    let itel = 1u64 | (1u64 << 1) | (u64::from(ite.intid) << 2) | (u64::from(ite.icid) << 32);
    let mut bytes = [0u8; 12];
    bytes[..8].copy_from_slice(&itel.to_le_bytes());
    bytes[8..].copy_from_slice(&0x3ffu32.to_le_bytes());
    write_itt_raw(mem, itt_addr, eventid, &bytes)
}

pub(super) fn clear_translation(
    st: &mut GicState,
    mem: &dyn GuestMemory,
    cmd0: u64,
    cmd1: u64,
    discard: bool,
) -> Result<bool, VmmError> {
    let devid = (cmd0 >> 32) as u32;
    let eventid = (cmd1 & 0xffff_ffff) as u32;
    let Some(device) = st.its.devices.get(&devid).cloned() else {
        return Ok(true);
    };
    let ite = device.events.get(&eventid).copied();
    let pending_sync = if let Some(ite) = ite {
        if let Some(lpi) = st.lpis.get(&ite.intid) {
            let old_target = lpi.target;
            let changed = sync_lpi_pending_table_for(st, mem, ite.intid, old_target, false)?;
            Some((ite.intid, old_target, changed))
        } else {
            None
        }
    } else {
        None
    };
    if discard && device.itt_addr != 0 {
        let zero = [0u8; 12];
        if let Err(err) = write_itt_raw(mem, device.itt_addr, eventid, &zero) {
            let rollback = match pending_sync {
                Some((intid, target, true)) => {
                    sync_lpi_pending_table_for(st, mem, intid, target, true)
                        .map(|_| ())
                        .err()
                }
                _ => None,
            };
            return Err(finish_with_rollback(err, rollback));
        }
    }
    if let Some(ite) = ite
        && let Some(lpi) = st.lpis.get_mut(&ite.intid)
    {
        lpi.pending = false;
    }
    if discard && let Some(dev) = st.its.devices.get_mut(&devid) {
        dev.events.remove(&eventid);
    }
    Ok(true)
}

pub(super) fn move_collection(
    st: &mut GicState,
    mem: &dyn GuestMemory,
    cmd0: u64,
    cmd1: u64,
    cmd2: u64,
) -> Result<bool, VmmError> {
    let devid = (cmd0 >> 32) as u32;
    let eventid = (cmd1 & 0xffff_ffff) as u32;
    let new_icid = (cmd2 & 0xffff) as u16;
    let Some(collection) = st.its.collections.get(&new_icid) else {
        return Ok(false);
    };
    if !collection.valid || usize::from(collection.rdbase) >= st.redist.len() {
        return Ok(false);
    }
    let new_vcpu = collection.rdbase;
    let Some(device) = st.its.devices.get(&devid).cloned() else {
        return Ok(true);
    };
    let Some(ite) = device.events.get(&eventid).copied() else {
        return Ok(true);
    };
    let prev_lpi = st.lpis.get(&ite.intid).copied();
    let move_pending = prev_lpi.is_some_and(|lpi| lpi.pending && lpi.target != new_vcpu);
    let old_itt = if device.itt_addr != 0 {
        Some(read_itt_raw(mem, device.itt_addr, eventid)?)
    } else {
        None
    };
    let target_changed = if move_pending {
        sync_lpi_pending_table_for(st, mem, ite.intid, new_vcpu, true)?
    } else {
        false
    };
    let new_ite = ItEntry {
        icid: new_icid,
        ..ite
    };
    if let Err(err) = write_itt_entry(mem, device.itt_addr, eventid, &new_ite) {
        let rollback = if target_changed {
            sync_lpi_pending_table_for(st, mem, ite.intid, new_vcpu, false)
                .map(|_| ())
                .err()
        } else {
            None
        };
        return Err(finish_with_rollback(err, rollback));
    }
    if move_pending {
        let old_vcpu = prev_lpi.map_or(new_vcpu, |lpi| lpi.target);
        if let Err(err) = sync_lpi_pending_table_for(st, mem, ite.intid, old_vcpu, false) {
            let mut rollback = None;
            if target_changed {
                rollback = merge_rollback(
                    rollback,
                    sync_lpi_pending_table_for(st, mem, ite.intid, new_vcpu, false).map(|_| ()),
                );
            }
            if let Some(old) = old_itt {
                rollback =
                    merge_rollback(rollback, write_itt_raw(mem, device.itt_addr, eventid, &old));
            }
            return Err(finish_with_rollback(err, rollback));
        }
    }
    if let Some(mut lpi) = prev_lpi {
        lpi.target = new_vcpu;
        st.lpis.insert(ite.intid, lpi);
    }
    if let Some(dev) = st.its.devices.get_mut(&devid) {
        dev.events.insert(eventid, new_ite);
    }
    Ok(true)
}

pub(super) fn move_all_collections(
    st: &mut GicState,
    mem: &dyn GuestMemory,
    cmd2: u64,
    cmd3: u64,
) -> Result<bool, VmmError> {
    let from = ((cmd2 >> 16) & 0xffff) as u16;
    let to = ((cmd3 >> 16) & 0xffff) as u16;
    if usize::from(from) >= st.redist.len() || usize::from(to) >= st.redist.len() {
        return Ok(false);
    }
    if from == to {
        return Ok(true);
    }
    let pending: Vec<(u32, u16)> = st
        .lpis
        .iter()
        .filter(|(_, lpi)| lpi.pending && lpi.target == from)
        .map(|(&intid, lpi)| (intid, lpi.target))
        .collect();
    let mut target_set = Vec::new();
    for &(intid, _) in &pending {
        match sync_lpi_pending_table_for(st, mem, intid, to, true) {
            Ok(true) => target_set.push(intid),
            Ok(false) => {}
            Err(err) => {
                let mut rollback = None;
                for &done in &target_set {
                    rollback = merge_rollback(
                        rollback,
                        sync_lpi_pending_table_for(st, mem, done, to, false).map(|_| ()),
                    );
                }
                return Err(finish_with_rollback(err, rollback));
            }
        }
    }
    let mut source_cleared = Vec::new();
    for &(intid, old) in &pending {
        match sync_lpi_pending_table_for(st, mem, intid, old, false) {
            Ok(true) => source_cleared.push((intid, old)),
            Ok(false) => {}
            Err(err) => {
                let mut rollback = None;
                for &done in &target_set {
                    rollback = merge_rollback(
                        rollback,
                        sync_lpi_pending_table_for(st, mem, done, to, false).map(|_| ()),
                    );
                }
                for &(done, oldv) in &source_cleared {
                    rollback = merge_rollback(
                        rollback,
                        sync_lpi_pending_table_for(st, mem, done, oldv, true).map(|_| ()),
                    );
                }
                return Err(finish_with_rollback(err, rollback));
            }
        }
    }
    for &(intid, _) in &pending {
        if let Some(lpi) = st.lpis.get_mut(&intid) {
            lpi.target = to;
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combined_rollback_error_contains_primary_and_rollback_messages() {
        let primary = VmmError::MemoryMap("primary guest write failed".into());
        let rollback = VmmError::MemoryMap("rollback guest write failed".into());
        let combined = finish_with_rollback(primary, Some(rollback));
        let text = combined.to_string();
        assert!(text.contains("primary guest write failed"), "{text}");
        assert!(text.contains("rollback guest write failed"), "{text}");
    }
}
