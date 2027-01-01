//! Shared rollback and lifetime rules for BAR and pool mappings.
use super::{Host, HostSpan, ReimsGpuBackend, error};
use fyrun_memory::{BarUpdate, GuestMemoryManager, MemoryBacking, RegionId};
use fyrun_types::{
    AddressRangeKind, Gpa, HostMapping, HostRegionKind, MappingToken, MemoryProt, SharedPoolSlice,
    VmmError,
};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

struct Backing {
    span: HostSpan,
    _owner: Arc<dyn ReimsGpuBackend>,
}

// SAFETY: Only backend-provided spans are wrapped. The Arc pins BAR memory. For pool
// pieces the FIFO also withholds pool_removed until the last Backing is dropped.
// All accesses use guest_mem_ops, never references to the guest's bytes.
unsafe impl MemoryBacking for Backing {
    fn as_ptr(&self) -> *mut u8 {
        self.span.ptr.as_ptr()
    }
    fn len(&self) -> usize {
        self.span.len as usize
    }
    fn host_region_kind(&self) -> HostRegionKind {
        HostRegionKind::Anonymous
    }
}

pub(super) enum Target<'a, 'm> {
    Pool,
    Bar(Option<&'a mut BarUpdate<'m>>),
}

pub(super) struct Mapping {
    pub gpa: Gpa,
    pub token: Option<MappingToken>,
    id: Option<RegionId>,
    backing: Weak<Backing>,
    owner: Arc<dyn ReimsGpuBackend>,
}

impl HostSpan {
    pub(super) fn validate(self) -> Result<(), VmmError> {
        let addr = self.ptr.as_ptr().addr();
        if !addr.is_multiple_of(4096)
            || self.len == 0
            || self.len > isize::MAX as u64
            || addr.checked_add(self.len as usize).is_none()
        {
            return Err(error("invalid GPU mapping"));
        }
        Ok(())
    }
}

impl Mapping {
    /// Publish the manager ID before attempting the HV map. On error the slot
    /// retains any unfinished retirement for the caller to retry.
    pub fn install(
        slot: &mut Option<Self>,
        host: &Host,
        mem: &GuestMemoryManager,
        backend: &Arc<dyn ReimsGpuBackend>,
        gpa: Gpa,
        span: HostSpan,
        mut target: Target<'_, '_>,
    ) -> Result<(), VmmError> {
        let pool = matches!(target, Target::Pool);
        span.validate()?;
        if slot.is_some() {
            return Err(error("GPU mapping still occupied"));
        }
        let track_dirty = !pool && host.tracking();
        let backing = Arc::new(Backing {
            span,
            _owner: backend.clone(),
        });
        // An observer may still own a pin after a failed external map. Track
        // the backing before publication so pool_removed cannot free it early.
        let mapping = slot.insert(Self {
            gpa,
            token: None,
            id: None,
            backing: Arc::downgrade(&backing),
            owner: backend.clone(),
        });
        let id = if let Target::Bar(Some(batch)) = &mut target {
            batch.map(gpa, backing, track_dirty)?
        } else if pool {
            mem.map_shared_pool_slice(
                SharedPoolSlice {
                    gpa,
                    length: span.len,
                },
                backing,
                0,
                MemoryProt::RW,
            )?
        } else {
            mem.map_region_slice(
                gpa,
                backing,
                0,
                span.len,
                if gpa.0 >= 1 << 32 {
                    AddressRangeKind::PciMmio64
                } else {
                    AddressRangeKind::PciMmio32
                },
                MemoryProt::RW,
                track_dirty,
            )?
        };
        mapping.id = Some(id);
        let desc = HostMapping {
            host_ptr: span.ptr.as_ptr().addr(),
            byte_len: span.len,
            backing: HostRegionKind::Anonymous,
            backing_offset: 0,
            prot: MemoryProt::RW,
            track_dirty,
        };
        // SAFETY: Backing and Mapping pin the allocation. Even on teardown failure Drop
        // keeps the owner live, and the pool worker never releases an active piece.
        match unsafe { host.hv.map_region(gpa, desc) } {
            Ok(token) => {
                mapping.token = Some(token);
                Ok(())
            }
            Err(e) => {
                Self::remove(slot, host, mem, target)
                    .map_err(|rollback| error(format!("{e}, rollback: {rollback}")))?;
                Err(e)
            }
        }
    }

    pub fn remove(
        slot: &mut Option<Self>,
        host: &Host,
        mem: &GuestMemoryManager,
        target: Target<'_, '_>,
    ) -> Result<(), VmmError> {
        let pool = matches!(target, Target::Pool);
        let Some(m) = slot else {
            return Ok(());
        };
        if let Some(token) = m.token {
            host.hv.unmap_region(token)?;
            m.token = None;
        }
        if let (Target::Bar(Some(batch)), Some(id)) = (target, m.id) {
            batch.remove(id)?;
            m.id = None;
        } else if let Some(id) = m.id {
            let interval = Duration::from_millis(50);
            loop {
                match mem.unmap_region_and_wait(id, interval) {
                    Ok(()) => {
                        m.id = None;
                        break;
                    }
                    Err(VmmError::MemoryMap(msg))
                        if pool && !host.closed() && msg.starts_with("timed out waiting for ") =>
                    {
                        continue;
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        // RegionLease::drop wakes the drainer before dropping its own region Arc.
        // Give it and any transient snapshot readers time to release the backing.
        if pool {
            let mut closing_since = None;
            while m.backing.strong_count() != 0 {
                if host.closed()
                    && closing_since.get_or_insert_with(Instant::now).elapsed()
                        >= Duration::from_millis(200)
                {
                    return Err(error("pool backing still referenced"));
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        *slot = None;
        Ok(())
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        if self.token.is_some() || self.id.is_some() {
            // If unwinding or retirement failed, nobody can certify that HV/DMA stopped.
            std::mem::forget(self.owner.clone());
        }
    }
}
