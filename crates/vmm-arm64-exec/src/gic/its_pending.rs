//! GICv3 ITS LPI ID bounds and guest pending-table mirroring.
use super::state::{GicState, LPI_FIRST, MAX_LPI_EXCLUSIVE};
use std::collections::{BTreeMap, btree_map::Entry};
use vmm_contracts::{Gpa, GuestMemory, VmmError};

pub(super) fn valid_lpi(intid: u32) -> bool {
    (LPI_FIRST..MAX_LPI_EXCLUSIVE).contains(&intid)
}

fn pending_address(st: &GicState, intid: u32, vcpu: u16) -> Result<Option<u64>, VmmError> {
    if !valid_lpi(intid) {
        return Ok(None);
    }
    let Some(red) = st.redist.get(usize::from(vcpu)) else {
        return Ok(None);
    };
    let base = red.pendbaser & 0x000F_FFFF_FFFF_0000;
    if base == 0 {
        return Ok(None);
    }
    let Some(addr) = base.checked_add(u64::from(intid / 8)) else {
        return Err(VmmError::Device(
            "LPI pending table address overflow".into(),
        ));
    };
    Ok(Some(addr))
}

fn update_bit(byte: u8, intid: u32, pending: bool) -> u8 {
    let bit = 1u8 << (intid % 8);
    if pending { byte | bit } else { byte & !bit }
}

/// Stage one original and one final value per guest byte, including LPIs
/// sharing a byte. No guest writes until every destination has been read.
pub(super) fn restore_pending_tables(st: &GicState, mem: &dyn GuestMemory) -> Result<(), VmmError> {
    let mut bytes = BTreeMap::new();
    for (&intid, lpi) in &st.lpis {
        let Some(addr) = pending_address(st, intid, lpi.target)? else {
            continue;
        };
        let (_, next) = match bytes.entry(Gpa(addr)) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => {
                let mut byte = [0];
                mem.read_gpa(Gpa(addr), &mut byte)?;
                e.insert((byte[0], byte[0]))
            }
        };
        *next = update_bit(*next, intid, lpi.pending);
    }

    bytes.retain(|_, (old, next)| old != next);
    commit_changes(&bytes, |gpa, value| mem.write_gpa(gpa, &[value]))
}

fn commit_changes(
    bytes: &BTreeMap<Gpa, (u8, u8)>,
    mut write: impl FnMut(Gpa, u8) -> Result<(), VmmError>,
) -> Result<(), VmmError> {
    for (&gpa, &(_, next)) in bytes {
        if let Err(err) = write(gpa, next) {
            // Include the failing byte: the backend might report a late error.
            let mut rollback = None;
            for (&dest, &(old, _)) in bytes.range(..=gpa).rev() {
                rollback = merge_rollback(rollback, write(dest, old));
            }
            return Err(finish_with_rollback(err, rollback));
        }
    }
    Ok(())
}

fn combine_errors(primary: VmmError, rollback: VmmError) -> VmmError {
    VmmError::Device(format!("{primary}; rollback failed: {rollback}"))
}

pub(super) fn merge_rollback(
    current: Option<VmmError>,
    next: Result<(), VmmError>,
) -> Option<VmmError> {
    match next {
        Ok(()) => current,
        Err(err) => Some(match current {
            Some(prev) => combine_errors(prev, err),
            None => err,
        }),
    }
}

pub(super) fn finish_with_rollback(primary: VmmError, rollback: Option<VmmError>) -> VmmError {
    match rollback {
        Some(err) => combine_errors(primary, err),
        None => primary,
    }
}

/// Mirrors one LPI pending bit into the pending table of an explicit target redistributor.
/// Returns `Ok(true)` iff the guest pending-table bit actually changed (and was written).
pub(super) fn sync_lpi_pending_table_for(
    st: &GicState,
    mem: &dyn GuestMemory,
    intid: u32,
    vcpu: u16,
    pending: bool,
) -> Result<bool, VmmError> {
    let Some(addr) = pending_address(st, intid, vcpu)? else {
        return Ok(false);
    };
    let mut byte = [0];
    mem.read_gpa(Gpa(addr), &mut byte)?;
    let next = update_bit(byte[0], intid, pending);
    if next == byte[0] {
        return Ok(false);
    }
    mem.write_gpa(Gpa(addr), &[next])?;
    Ok(true)
}

/// Mirrors one LPI pending bit into the guest pending table selected by its target's GICR_PENDBASER.
pub(super) fn sync_lpi_pending_table(
    st: &GicState,
    mem: &dyn GuestMemory,
    intid: u32,
    pending: bool,
) -> Result<bool, VmmError> {
    let Some(lpi) = st.lpis.get(&intid) else {
        return Ok(false);
    };
    sync_lpi_pending_table_for(st, mem, intid, lpi.target, pending)
}

#[test]
fn late_write_failure_undoes_only_attempted_bytes_and_reports_rollback_errors() {
    let changes = BTreeMap::from([
        (Gpa(0), (0x40, 0x41)),
        (Gpa(1), (0x20, 0x22)),
        (Gpa(2), (0x10, 0x14)),
        (Gpa(3), (0x80, 0x88)),
    ]);
    for fail_undo in [false, true] {
        let mut ram = [0x40, 0x20, 0x10, 0x80];
        let mut writes = Vec::new();
        let err = commit_changes(&changes, |gpa, value| {
            writes.push(gpa.0);
            ram[gpa.0 as usize] = value;
            match writes.len() {
                3 => Err(VmmError::MemoryMap("late write error".into())),
                4 if fail_undo => Err(VmmError::MemoryMap("late undo error".into())),
                _ => Ok(()),
            }
        })
        .unwrap_err()
        .to_string();
        assert!(err.contains("late write error"));
        assert_eq!(err.contains("late undo error"), fail_undo);
        assert_eq!(writes, [0, 1, 2, 2, 1, 0]);
        assert_eq!(ram, [0x40, 0x20, 0x10, 0x80]);
    }
}
