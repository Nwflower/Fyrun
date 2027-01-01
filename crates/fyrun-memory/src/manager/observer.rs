//! Serialize external mappings and publish a whole BAR change in one DMA snapshot.
use super::{GuestMemoryManager, ManagedRegion, MemoryBacking, RegionId, RegionLease, map_err};
use fyrun_types::{AddressRangeKind, Gpa, MemoryProt, VmmError};
use std::sync::Arc;

/// Installed before vCPU startup. All calls run under the memory writer lock.
/// Never re-enter a writer. On begin failure leave execution unchanged or stopped.
pub trait MappingObserver: Send + Sync {
    /// Block CPU entry until the returned transaction commits or aborts.
    fn begin(&self) -> Result<Box<dyn MappingTransaction + '_>, VmmError>;
}

/// Keep the execution barrier active across device edits, apply and publication.
/// Dropping without commit MUST stop execution before releasing the barrier:
/// another device or the external address space may already have changed.
pub trait MappingTransaction {
    /// Withdraw old IDs before adding new mappings. Pin each lease until the
    /// mapping is gone, even on partial failure. Complete all fallible work here.
    fn apply(
        &mut self,
        removed: &[RegionId],
        added: Vec<(AddressRangeKind, RegionLease)>,
    ) -> Result<(), VmmError>;

    /// The DMA snapshot is now published. Release the execution barrier.
    fn commit(self: Box<Self>);
}

pub(super) fn pin(
    regions: &[Arc<ManagedRegion>],
) -> Result<Vec<(AddressRangeKind, RegionLease)>, VmmError> {
    regions
        .iter()
        .map(|r| Ok((r.kind, r.try_acquire(0, r.len as usize)?)))
        .collect()
}

impl GuestMemoryManager {
    /// Replay all initial mappings and subscribe without a gap. Discard the
    /// external address space if replay fails. Registration cannot be replaced.
    pub fn set_mapping_observer(&self, observer: Arc<dyn MappingObserver>) -> Result<(), VmmError> {
        let _writer = self
            .writer_lock
            .lock()
            .map_err(|_| map_err("memory writer lock poisoned"))?;
        if self.observer.get().is_some() {
            return Err(map_err("mapping observer already installed"));
        }
        let mut tx = observer.begin()?;
        tx.apply(&[], pin(&self.load_snapshot()?.regions)?)?;
        self.observer
            .set(observer.clone())
            .map_err(|_| map_err("mapping observer already installed"))?;
        tx.commit();
        Ok(())
    }

    pub(super) fn begin_update(
        &self,
    ) -> Result<Option<Box<dyn MappingTransaction + '_>>, VmmError> {
        self.observer.get().map(|o| o.begin()).transpose()
    }

    /// Enclose all MMIO and memory edits for one PCI change. Without an
    /// observer, use the normal per-region hypervisor and rollback protocol.
    /// With one, use only the supplied builder for memory edits in the closure.
    /// No shared-pool release or lease drain may run inside this barrier.
    pub fn with_bar_update(
        &self,
        edit: impl FnOnce(Option<&mut BarUpdate<'_>>) -> Result<(), VmmError>,
    ) -> Result<(), VmmError> {
        let Some(observer) = self.observer.get() else {
            return edit(None);
        };
        let _writer = self
            .writer_lock
            .lock()
            .map_err(|_| map_err("memory writer lock poisoned"))?;
        let current = self.load_snapshot()?;
        let mut batch = BarUpdate {
            manager: self,
            regions: current.regions.clone(),
            removed: Vec::new(),
            added: Vec::new(),
        };
        let tx = observer.begin()?;
        edit(Some(&mut batch))?;
        self.publish_regions(batch.regions, &batch.removed, &batch.added, Some(tx))
    }
}

/// Private view of device BARs under construction. A removed BAR needs no
/// synchronous reclamation: each existing lease owns its backing until drop.
/// Do not use for pools that require an explicit reclamation acknowledgement.
pub struct BarUpdate<'a> {
    manager: &'a GuestMemoryManager,
    regions: Vec<Arc<ManagedRegion>>,
    removed: Vec<RegionId>,
    added: Vec<Arc<ManagedRegion>>,
}

impl BarUpdate<'_> {
    pub fn overlaps(&self, base: Gpa, size: u64) -> bool {
        self.regions
            .iter()
            .any(|r| r.gpa.0 < base.0.saturating_add(size) && base.0 < r.end())
    }

    pub fn remove(&mut self, id: RegionId) -> Result<(), VmmError> {
        let pos = self
            .regions
            .iter()
            .position(|r| {
                r.id == id
                    && matches!(
                        r.kind,
                        AddressRangeKind::PciMmio32 | AddressRangeKind::PciMmio64
                    )
            })
            .ok_or_else(|| map_err("unknown memory BAR"))?;
        self.regions.remove(pos);
        if let Some(i) = self.added.iter().position(|r| r.id == id) {
            self.added.remove(i);
        } else {
            self.removed.push(id);
        }
        Ok(())
    }

    pub fn map(
        &mut self,
        gpa: Gpa,
        backing: Arc<dyn MemoryBacking>,
        track_dirty: bool,
    ) -> Result<RegionId, VmmError> {
        let len = backing.len() as u64;
        let kind = if gpa.0 >= 1 << 32 {
            AddressRangeKind::PciMmio64
        } else {
            AddressRangeKind::PciMmio32
        };
        let r = self.manager.build_region(
            &self.regions,
            gpa,
            backing,
            0,
            len,
            kind,
            MemoryProt::RW,
            track_dirty,
        )?;
        self.regions.push(r.clone());
        let id = r.id;
        self.added.push(r);
        Ok(id)
    }
}
