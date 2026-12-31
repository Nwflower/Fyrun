//! GPA mapping table: map/unmap lifecycle, dirty tracking, prefault, and emulator RAM access.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use vmm_contracts::guest_mem_ops::{guest_read_bytes, guest_write_bytes};
use vmm_contracts::{Gpa, HostMapping, MappingToken, MemoryProt, VmmError};
use windows_sys::Win32::System::Hypervisor::*;

use crate::caps::optional_exports;
use crate::ffi::{HR_SECOND_MAPPED_PARTITION, Partition, hr_err, hv_err, report_teardown};

const PAGE: u64 = 4096;

fn map_err(msg: impl Into<String>) -> VmmError {
    VmmError::MemoryMap(msg.into())
}

struct Mapping {
    token: MappingToken,
    gpa: u64,
    byte_len: u64,
    host_ptr: usize,
    prot: MemoryProt,
    /// Pages the instruction emulator wrote from the host side, which WHP's own bitmap never
    /// sees. Present exactly when the mapping was created with dirty tracking.
    emulated_dirty: Option<Box<[AtomicU64]>>,
}

impl Mapping {
    fn contains(&self, gpa: u64, len: u64) -> bool {
        gpa >= self.gpa && gpa - self.gpa < self.byte_len && len <= self.byte_len - (gpa - self.gpa)
    }

    /// Validates a non-empty page-aligned sub-range and returns its GPA.
    fn sub_range(&self, offset: u64, byte_len: u64) -> Result<u64, VmmError> {
        if byte_len == 0 || !offset.is_multiple_of(PAGE) || !byte_len.is_multiple_of(PAGE) {
            return Err(map_err("sub-range must be non-empty and 4 KiB aligned"));
        }
        let end = offset
            .checked_add(byte_len)
            .ok_or_else(|| map_err("sub-range offset overflow"))?;
        if end > self.byte_len {
            return Err(map_err("sub-range exceeds mapping"));
        }
        Ok(self.gpa + offset)
    }
}

/// Where an emulated memory operand landed.
pub(crate) enum RamAccess {
    Done,
    NotRam,
}

/// All live mappings of one partition.
///
/// VM-Exits for device MMIO never touch this lock. It is taken by map/unmap/dirty queries and by
/// emulated instructions with a RAM operand, and is never held across a `VcpuExitHandler` call.
pub(crate) struct GuestMap {
    part: Arc<Partition>,
    dirty_tracking: bool,
    next_token: AtomicU64,
    mappings: RwLock<Vec<Mapping>>,
}

impl GuestMap {
    pub(crate) fn new(part: Arc<Partition>, dirty_tracking: bool) -> Self {
        Self {
            part,
            dirty_tracking,
            next_token: AtomicU64::new(1),
            mappings: RwLock::new(Vec::new()),
        }
    }

    fn read(&self) -> Result<RwLockReadGuard<'_, Vec<Mapping>>, VmmError> {
        self.mappings
            .read()
            .map_err(|_| map_err("mapping lock poisoned"))
    }

    fn write(&self) -> Result<RwLockWriteGuard<'_, Vec<Mapping>>, VmmError> {
        self.mappings
            .write()
            .map_err(|_| map_err("mapping lock poisoned"))
    }

    /// Maps `mapping` at `gpa`.
    ///
    /// # Safety
    /// `mapping` must satisfy the `HypervisorVm::map_region` contract: the host range stays valid
    /// until it is unmapped or the VM drops.
    pub(crate) unsafe fn map(
        &self,
        gpa: Gpa,
        mapping: HostMapping,
    ) -> Result<MappingToken, VmmError> {
        let HostMapping {
            host_ptr,
            byte_len,
            prot,
            track_dirty,
            ..
        } = mapping;
        if host_ptr == 0 || byte_len == 0 {
            return Err(map_err("null host pointer or zero length"));
        }
        if !gpa.0.is_multiple_of(PAGE)
            || !byte_len.is_multiple_of(PAGE)
            || !(host_ptr as u64).is_multiple_of(PAGE)
        {
            return Err(map_err(format!(
                "gpa {:#x}, host {host_ptr:#x}, and length {byte_len:#x} must be 4 KiB aligned",
                gpa.0
            )));
        }
        let end = gpa
            .0
            .checked_add(byte_len)
            .ok_or_else(|| map_err("GPA range overflow"))?;
        let tracked = track_dirty && self.dirty_tracking;
        let flags = [
            (prot.read, WHvMapGpaRangeFlagRead),
            (prot.write, WHvMapGpaRangeFlagWrite),
            (prot.execute, WHvMapGpaRangeFlagExecute),
            (tracked, WHvMapGpaRangeFlagTrackDirtyPages),
        ]
        .into_iter()
        .filter(|&(wanted, _)| wanted)
        .fold(WHvMapGpaRangeFlagNone, |acc, (_, flag)| acc | flag);

        let mut table = self.write()?;
        // WHP silently replaces an overlapped mapping, which would leave the older token stale.
        if let Some(old) = table
            .iter()
            .find(|m| gpa.0 < m.gpa + m.byte_len && m.gpa < end)
        {
            return Err(map_err(format!(
                "[{:#x}..{end:#x}) overlaps mapping {} at {:#x}",
                gpa.0, old.token.0, old.gpa
            )));
        }
        // SAFETY: the caller guarantees the host range; the GPA range is aligned and unmapped.
        let hr = unsafe {
            WHvMapGpaRange(
                self.part.handle,
                host_ptr as *const core::ffi::c_void,
                gpa.0,
                byte_len,
                flags,
            )
        };
        if hr == HR_SECOND_MAPPED_PARTITION {
            return Err(hv_err(
                "WHvMapGpaRange",
                format!(
                    "HRESULT=0x{hr:08x} (Win10 allows one partition with mapped memory per process)"
                ),
            ));
        }
        hr_err("WHvMapGpaRange", hr)?;
        let token = MappingToken(self.next_token.fetch_add(1, Ordering::Relaxed));
        table.push(Mapping {
            token,
            gpa: gpa.0,
            byte_len,
            host_ptr,
            prot,
            emulated_dirty: tracked.then(|| {
                (0..(byte_len / PAGE).div_ceil(64))
                    .map(|_| AtomicU64::new(0))
                    .collect()
            }),
        });
        Ok(token)
    }

    /// Unmaps `token`. The token survives a failed unmap so the caller can retry.
    pub(crate) fn unmap(&self, token: MappingToken) -> Result<(), VmmError> {
        let mut table = self.write()?;
        let index = table
            .iter()
            .position(|m| m.token == token)
            .ok_or_else(|| unknown(token))?;
        let (gpa, len) = (table[index].gpa, table[index].byte_len);
        // SAFETY: this is exactly the span mapped under `token`.
        hr_err("WHvUnmapGpaRange", unsafe {
            WHvUnmapGpaRange(self.part.handle, gpa, len)
        })?;
        table.swap_remove(index);
        Ok(())
    }

    /// Unmaps everything when the VM drops, even if vCPU handles still keep the partition alive.
    pub(crate) fn unmap_all(&self) {
        let mut table = self
            .mappings
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for m in table.drain(..) {
            // SAFETY: this is exactly a span mapped by `map` and not yet unmapped.
            report_teardown("WHvUnmapGpaRange", unsafe {
                WHvUnmapGpaRange(self.part.handle, m.gpa, m.byte_len)
            });
        }
    }

    /// Reads and clears the dirty bits of a sub-range: WHP's bitmap merged with emulator writes.
    pub(crate) fn query_dirty(
        &self,
        token: MappingToken,
        offset: u64,
        byte_len: u64,
        bitmap: &mut [u64],
    ) -> Result<(), VmmError> {
        let table = self.read()?;
        let mapping = find(&table, token)?;
        let gpa = mapping.sub_range(offset, byte_len)?;
        let words = (byte_len / PAGE).div_ceil(64);
        if (bitmap.len() as u64) < words {
            return Err(map_err(format!(
                "dirty bitmap too small: got {} words, need {words}",
                bitmap.len()
            )));
        }
        let bytes =
            u32::try_from(words * 8).map_err(|_| map_err("dirty bitmap byte size exceeds u32"))?;
        let Some(emulated) = &mapping.emulated_dirty else {
            return Err(map_err(format!(
                "mapping {} has no dirty tracking",
                token.0
            )));
        };
        let bitmap = &mut bitmap[..words as usize];
        // WHP writes the bitmap in 32-bit units and leaves the rest of the last word untouched.
        bitmap.fill(0);
        // SAFETY: `bitmap` is writable for `bytes` bytes and the GPA range lies in one mapping.
        hr_err("WHvQueryGpaRangeDirtyBitmap", unsafe {
            WHvQueryGpaRangeDirtyBitmap(self.part.handle, gpa, byte_len, bitmap.as_mut_ptr(), bytes)
        })?;
        merge_dirty(emulated, offset / PAGE, byte_len / PAGE, bitmap);
        Ok(())
    }

    /// Populates second-level mappings where `WHvAdviseGpaRange` exists; a no-op hint on Win10.
    pub(crate) fn prefault(
        &self,
        token: MappingToken,
        offset: u64,
        byte_len: u64,
    ) -> Result<(), VmmError> {
        // Held across the call below, so the range cannot be unmapped or remapped meanwhile.
        let table = self.read()?;
        let mapping = find(&table, token)?;
        let gpa = mapping.sub_range(offset, byte_len)?;
        let Some(advise) = optional_exports().advise_gpa_range else {
            return Ok(());
        };
        let range = WHV_MEMORY_RANGE_ENTRY {
            GuestAddress: gpa,
            SizeInBytes: byte_len,
        };
        let populate = WHV_ADVISE_GPA_RANGE_POPULATE {
            Flags: WHV_ADVISE_GPA_RANGE_POPULATE_FLAGS { AsUINT32: 0 },
            AccessType: if mapping.prot.write {
                WHvMemoryAccessWrite
            } else {
                WHvMemoryAccessRead
            },
        };
        // SAFETY: `range` and `populate` outlive the call and match their documented sizes.
        hr_err("WHvAdviseGpaRange", unsafe {
            advise(
                self.part.handle,
                &range,
                1,
                WHvAdviseGpaRangeCodePopulate,
                (&raw const populate).cast(),
                size_of::<WHV_ADVISE_GPA_RANGE_POPULATE>() as u32,
            )
        })
    }

    /// Serves an emulated load from guest RAM, or reports that `gpa` belongs to a device.
    pub(crate) fn read_ram(&self, gpa: u64, dst: &mut [u8]) -> Result<RamAccess, VmmError> {
        let table = self.read()?;
        let Some(m) = table
            .iter()
            .find(|m| m.prot.read && m.contains(gpa, dst.len() as u64))
        else {
            return Ok(RamAccess::NotRam);
        };
        let src = (m.host_ptr + (gpa - m.gpa) as usize) as *const u8;
        // SAFETY: the range is inside a live mapping, and the read guard blocks `unmap`.
        unsafe { guest_read_bytes(src, dst) };
        Ok(RamAccess::Done)
    }

    /// Serves an emulated store to writable guest RAM and marks the page dirty after the data.
    pub(crate) fn write_ram(&self, gpa: u64, src: &[u8]) -> Result<RamAccess, VmmError> {
        let table = self.read()?;
        let Some(m) = table
            .iter()
            .find(|m| m.prot.write && m.contains(gpa, src.len() as u64))
        else {
            return Ok(RamAccess::NotRam);
        };
        let offset = gpa - m.gpa;
        let dst = (m.host_ptr + offset as usize) as *mut u8;
        // SAFETY: the range is inside a live writable mapping, and the read guard blocks `unmap`.
        unsafe { guest_write_bytes(dst, src) };
        if let (Some(bits), Some(last)) = (&m.emulated_dirty, src.len().checked_sub(1)) {
            for page in offset / PAGE..=(offset + last as u64) / PAGE {
                bits[(page / 64) as usize].fetch_or(1 << (page % 64), Ordering::AcqRel);
            }
        }
        Ok(RamAccess::Done)
    }
}

fn unknown(token: MappingToken) -> VmmError {
    map_err(format!("unknown mapping token {}", token.0))
}

fn find(table: &[Mapping], token: MappingToken) -> Result<&Mapping, VmmError> {
    table
        .iter()
        .find(|m| m.token == token)
        .ok_or_else(|| unknown(token))
}

/// Moves the bits of pages `[first_page, first_page + pages)` out of `src` into `dst` bit 0 up.
fn merge_dirty(src: &[AtomicU64], first_page: u64, pages: u64, dst: &mut [u64]) {
    for (i, out) in dst.iter_mut().enumerate() {
        let start = first_page + i as u64 * 64;
        let count = (pages - i as u64 * 64).min(64);
        let (word, shift) = ((start / 64) as usize, start % 64);
        let mask = u64::MAX >> (64 - count);
        *out |= take_bits(&src[word], mask << shift) >> shift;
        if shift + count > 64 {
            let high = 64 - shift;
            *out |= take_bits(&src[word + 1], mask >> high) << high;
        }
    }
}

fn take_bits(word: &AtomicU64, mask: u64) -> u64 {
    if word.load(Ordering::Acquire) & mask == 0 {
        0
    } else {
        word.fetch_and(!mask, Ordering::AcqRel) & mask
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_takes_only_the_queried_pages_across_word_boundaries() {
        let src: Vec<AtomicU64> = (0..3).map(|_| AtomicU64::new(u64::MAX)).collect();
        let mut dst = [0u64; 2];
        merge_dirty(&src, 60, 70, &mut dst);
        assert_eq!(dst, [u64::MAX, 0x3F]);
        assert_eq!(src[0].load(Ordering::Relaxed), (1 << 60) - 1);
        assert_eq!(src[1].load(Ordering::Relaxed), 0);
        assert_eq!(src[2].load(Ordering::Relaxed), !0b11);
        merge_dirty(&src, 60, 70, &mut dst);
        assert_eq!(dst, [u64::MAX, 0x3F], "bits are merged, not overwritten");
        let mut again = [0u64; 2];
        merge_dirty(&src, 60, 70, &mut again);
        assert_eq!(again, [0, 0], "taken bits stay cleared");
    }
}
