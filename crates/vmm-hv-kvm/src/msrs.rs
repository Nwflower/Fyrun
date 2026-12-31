use crate::{ffi::Msrs, ioctl as k};
use std::fs::File;
use vmm_contracts::{MsrEntry, VmmError};

fn transfer(fd: &File, entries: &mut [MsrEntry], write: bool) -> Result<(), VmmError> {
    for chunk in entries.chunks_mut(255) {
        let mut batch = Msrs::new(chunk.len())?;
        for (out, m) in batch.entries().iter_mut().zip(chunk.iter()) {
            out.index = m.index;
            out.data = m.value;
        }
        let (op, rc) = if write {
            ("KVM_SET_MSRS", k::set_msrs(fd, &mut batch))
        } else {
            ("KVM_GET_MSRS", k::get_msrs(fd, &mut batch))
        };
        let count = rc
            .map_err(|e| k::error(op, format!("batch starting at {:#x}: {e}", chunk[0].index)))?
            as usize;
        if let Some(m) = chunk.get(count) {
            return Err(k::error(op, format!("failed MSR index {:#x}", m.index)));
        }
        if !write {
            for (m, v) in chunk.iter_mut().zip(batch.entries()) {
                m.value = v.data;
            }
        }
    }
    Ok(())
}

pub fn get(fd: &File, indices: &[u32]) -> Result<Vec<MsrEntry>, VmmError> {
    let mut entries: Vec<_> = indices
        .iter()
        .map(|&index| MsrEntry { index, value: 0 })
        .collect();
    transfer(fd, &mut entries, false)?;
    Ok(entries)
}
pub fn set(fd: &File, entries: &[MsrEntry]) -> Result<(), VmmError> {
    transfer(fd, &mut entries.to_vec(), true)
}

#[cfg(test)]
#[test]
fn msr_batch_has_exact_dynamic_extent() {
    for n in [0, 1, 129, 255] {
        let mut batch = Msrs::new(n).unwrap();
        assert_eq!(batch.count(), n);
        assert_eq!(batch.entries().len(), n);
        assert_eq!(
            batch.entries().as_ptr() as usize,
            batch.as_mut_ptr() as usize + 8
        );
    }
}
