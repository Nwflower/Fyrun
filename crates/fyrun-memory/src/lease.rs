//! Lease-tracked region interior and pinned [`RegionLease`] handle.

use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use fyrun_types::guest_mem_ops::{guest_read_bytes, guest_write_bytes};
use fyrun_types::{
    AddressRangeKind, Gpa, HostMapping, HostRegionKind, MemoryProt, PinnedGuestSlice, VmmError,
};

use crate::backing::{MemoryBacking, RegionId};

pub(crate) fn map_err(msg: impl Into<String>) -> VmmError {
    VmmError::MemoryMap(msg.into())
}

pub(crate) struct ManagedRegion {
    pub(crate) id: RegionId,
    pub(crate) gpa: Gpa,
    pub(crate) len: u64,
    pub(crate) kind: AddressRangeKind,
    pub(crate) prot: MemoryProt,
    pub(crate) track_dirty: bool,
    pub(crate) backing: Arc<dyn MemoryBacking>,
    pub(crate) backing_slice_offset: usize,
    pub(crate) active_leases: AtomicUsize,
    pub(crate) retired: AtomicBool,
    pub(crate) drain_lock: Mutex<()>,
    pub(crate) drain_cv: Condvar,
}

impl ManagedRegion {
    pub(crate) fn end(&self) -> u64 {
        self.gpa.0.saturating_add(self.len)
    }

    pub(crate) fn host_ptr_at(&self, offset: usize) -> *mut u8 {
        // SAFETY: callers validate `offset <= self.len` and construction verified
        // `backing_slice_offset + self.len <= backing.len()` on an `unsafe trait MemoryBacking`.
        unsafe {
            self.backing
                .as_ptr()
                .add(self.backing_slice_offset + offset)
        }
    }

    pub(crate) fn host_mapping(&self) -> HostMapping {
        HostMapping {
            host_ptr: self.host_ptr_at(0) as usize,
            byte_len: self.len,
            backing: self.backing.host_region_kind(),
            backing_offset: self
                .backing
                .backing_offset()
                .saturating_add(self.backing_slice_offset as u64),
            prot: self.prot,
            track_dirty: self.track_dirty,
        }
    }

    pub(crate) fn try_acquire(
        self: &Arc<Self>,
        offset: usize,
        len: usize,
    ) -> Result<RegionLease, VmmError> {
        let end = offset
            .checked_add(len)
            .ok_or_else(|| map_err("lease offset overflow"))?;
        if (end as u64) > self.len {
            return Err(map_err("lease exceeds region bounds"));
        }
        self.active_leases.fetch_add(1, Ordering::SeqCst);
        if self.retired.load(Ordering::SeqCst) {
            self.release_one();
            return Err(map_err(format!(
                "region {} is retiring; lease denied",
                self.id.0
            )));
        }
        Ok(RegionLease {
            region: Arc::clone(self),
            offset,
            len,
        })
    }

    pub(crate) fn release_one(&self) {
        let prev = self.active_leases.fetch_sub(1, Ordering::SeqCst);
        if prev == 1
            && self.retired.load(Ordering::SeqCst)
            && let Ok(_guard) = self.drain_lock.lock()
        {
            self.drain_cv.notify_all();
        }
    }

    pub(crate) fn retire_and_wait(&self, timeout: Duration) -> Result<(), VmmError> {
        self.retired.store(true, Ordering::SeqCst);
        let deadline = Instant::now().checked_add(timeout);
        let mut guard = self
            .drain_lock
            .lock()
            .map_err(|_| map_err("region drain lock poisoned"))?;
        while self.active_leases.load(Ordering::SeqCst) > 0 {
            if let Some(limit) = deadline {
                let now = Instant::now();
                if now >= limit {
                    return Err(map_err(format!(
                        "timed out waiting for {} active lease(s) on region {}",
                        self.active_leases.load(Ordering::SeqCst),
                        self.id.0
                    )));
                }
                let (next_guard, _) = self
                    .drain_cv
                    .wait_timeout(guard, limit.saturating_duration_since(now))
                    .map_err(|_| map_err("region drain condvar poisoned"))?;
                guard = next_guard;
            } else {
                guard = self
                    .drain_cv
                    .wait(guard)
                    .map_err(|_| map_err("region drain condvar poisoned"))?;
            }
        }
        Ok(())
    }
}

/// Active pinned lease over a mapped guest region preventing unmap/free UAF until dropped.
pub struct RegionLease {
    pub(crate) region: Arc<ManagedRegion>,
    offset: usize,
    len: usize,
}

impl RegionLease {
    pub fn region_id(&self) -> RegionId {
        self.region.id
    }

    pub fn gpa(&self) -> Gpa {
        Gpa(self.region.gpa.0 + self.offset as u64)
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn prot(&self) -> MemoryProt {
        self.region.prot
    }

    pub fn host_ptr(&self) -> *mut u8 {
        self.region.host_ptr_at(self.offset)
    }

    pub fn host_va(&self) -> usize {
        self.host_ptr() as usize
    }

    pub fn host_region_kind(&self) -> HostRegionKind {
        self.region.backing.host_region_kind()
    }

    /// Exact byte offset of this lease's first byte within the underlying OS backing,
    /// or `None` on `u64` overflow.
    pub fn backing_offset(&self) -> Option<u64> {
        let local = self.region.backing_slice_offset.checked_add(self.offset)?;
        self.region
            .backing
            .backing_offset()
            .checked_add(local as u64)
    }

    /// Total mapped byte length of the underlying [`MemoryBacking`].
    pub fn backing_len(&self) -> usize {
        self.region.backing.len()
    }

    /// Converts this lease into a contract-level [`PinnedGuestSlice`] keeping the pin alive.
    pub fn into_pinned_slice(self) -> Result<PinnedGuestSlice, VmmError> {
        let ptr = NonNull::new(self.host_ptr())
            .ok_or_else(|| map_err("null backing pointer on region lease"))?;
        let len = self.len;
        let prot = self.region.prot;
        let pin: Arc<dyn std::any::Any + Send + Sync> = Arc::new(self);
        // SAFETY: `pin` owns the `RegionLease`, keeping `ptr..ptr+len` mapped and pinned until dropped.
        Ok(unsafe { PinnedGuestSlice::new(ptr, len, prot, pin) })
    }

    fn check_subrange(&self, rel_offset: usize, len: usize, write: bool) -> Result<(), VmmError> {
        if write && !self.region.prot.write {
            return Err(map_err("region is not writable"));
        }
        if !write && !self.region.prot.read {
            return Err(map_err("region is not readable"));
        }
        let end = rel_offset
            .checked_add(len)
            .ok_or_else(|| map_err("lease offset overflow"))?;
        if end > self.len {
            return Err(map_err("lease access out of bounds"));
        }
        Ok(())
    }

    pub fn read(&self, rel_offset: usize, dst: &mut [u8]) -> Result<(), VmmError> {
        self.check_subrange(rel_offset, dst.len(), false)?;
        if !dst.is_empty() {
            // SAFETY: `self` holds an active lease keeping backing alive; `[offset+rel_offset..+len)`
            // is within region bounds, and `guest_read_bytes` routes through opaque machine loads.
            unsafe {
                guest_read_bytes(self.region.host_ptr_at(self.offset + rel_offset), dst);
            }
        }
        Ok(())
    }

    pub fn write(&self, rel_offset: usize, src: &[u8]) -> Result<(), VmmError> {
        self.check_subrange(rel_offset, src.len(), true)?;
        if !src.is_empty() {
            // SAFETY: `self` holds an active lease keeping backing alive; `[offset+rel_offset..+len)`
            // is within region bounds, and `guest_write_bytes` routes through opaque machine stores.
            unsafe {
                guest_write_bytes(self.region.host_ptr_at(self.offset + rel_offset), src);
            }
        }
        Ok(())
    }
}

impl Drop for RegionLease {
    fn drop(&mut self) {
        self.region.release_one();
    }
}
