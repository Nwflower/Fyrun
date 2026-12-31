//! Multi-region edits share DeviceBus::mutate's single validation and publication point.
use super::{BusEdit, BusRegionId, DeviceBus, Gpa, IoPortEntry, MmioEntry, MmioHandler, VmmError};
use std::sync::{Arc, atomic::Ordering};

fn apply_single_edit(
    edit: &BusEdit,
    mmio: &mut Vec<MmioEntry>,
    io: &mut Vec<IoPortEntry>,
) -> Result<(), VmmError> {
    match *edit {
        BusEdit::RemapMmio {
            id,
            new_base,
            new_size,
        } => {
            let entry = mmio
                .iter_mut()
                .find(|e| e.id == id)
                .ok_or_else(|| VmmError::Device(format!("unknown MMIO region {}", id.0)))?;
            entry.base = new_base;
            entry.size = new_size;
        }
        BusEdit::UnregisterMmio(id) => {
            let before = mmio.len();
            mmio.retain(|e| e.id != id);
            if mmio.len() == before {
                return Err(VmmError::Device(format!("unknown MMIO region {}", id.0)));
            }
        }
        BusEdit::RemapIo {
            id,
            new_base,
            new_size,
        } => {
            let entry = io
                .iter_mut()
                .find(|e| e.id == id)
                .ok_or_else(|| VmmError::Device(format!("unknown I/O region {}", id.0)))?;
            entry.base = new_base;
            entry.size = new_size;
        }
        BusEdit::UnregisterIo(id) => {
            let before = io.len();
            io.retain(|e| e.id != id);
            if io.len() == before {
                return Err(VmmError::Device(format!("unknown I/O region {}", id.0)));
            }
        }
    }
    Ok(())
}

impl DeviceBus {
    /// Atomically applies multiple BAR remap/unmap edits and returns the published generation.
    pub fn apply_batch(&self, edits: &[BusEdit]) -> Result<u64, VmmError> {
        self.mutate(|mmio, io| {
            for edit in edits {
                apply_single_edit(edit, mmio, io)?;
            }
            Ok(())
        })
        .map(|(generation, ())| generation)
    }

    /// Replace MMIO apertures in one snapshot, returning new IDs in insertion order.
    /// Unknown or repeated IDs and invalid final ranges leave the old snapshot live.
    pub fn replace_mmio_set(
        &self,
        remove: &[BusRegionId],
        insert: &[(Gpa, u64, Arc<dyn MmioHandler>)],
    ) -> Result<Vec<BusRegionId>, VmmError> {
        if remove.is_empty() && insert.is_empty() {
            return Ok(Vec::new());
        }
        self.mutate(|mmio, io| {
            for &id in remove {
                apply_single_edit(&BusEdit::UnregisterMmio(id), mmio, io)?;
            }
            let mut ids = Vec::with_capacity(insert.len());
            for (base, size, handler) in insert {
                let id = BusRegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
                mmio.push(MmioEntry {
                    id,
                    base: *base,
                    size: *size,
                    handler: handler.clone(),
                });
                ids.push(id);
            }
            Ok(ids)
        })
        .map(|(_, ids)| ids)
    }
}
