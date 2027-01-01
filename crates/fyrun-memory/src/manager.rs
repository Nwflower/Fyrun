//! Guest RAM & lease-tracked dynamic GPA region manager (OS-agnostic).
//!
//! Implements [`fyrun_types::GuestMemory`] over split low/high RAM and dynamically mapped
//! regions (e.g. `reims-graphics-pci` Shared Pool slices) with explicit [`RegionLease`]
//! tracking so backing memory cannot be unmapped or freed while DMA/GPU leases remain live.
//! Never forms long-lived `&mut [u8]` references over live guest RAM.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};

mod observer;
pub use observer::{BarUpdate, MappingObserver, MappingTransaction};
use std::time::Duration;

use fyrun_types::guest_mem_ops::{guest_load_u16_acquire, guest_store_u16_release};
use fyrun_types::{
    AddressRange, AddressRangeKind, AddressSpacePlan, Gpa, GuestMemory, HostMapping, MemoryLayout,
    MemoryProt, PinnedGuestSlice, SharedPoolSlice, VmmError,
};

use crate::backing::{AlignedBacking, MemoryBacking, PAGE_SIZE, RamGpaTranslator, RegionId};
use crate::lease::RegionLease;

use crate::lease::{ManagedRegion, map_err};

struct MemorySnapshot {
    regions: Vec<Arc<ManagedRegion>>,
    total_ram_bytes: u64,
}

impl MemorySnapshot {
    fn find(&self, gpa: Gpa, len: usize) -> Result<(&Arc<ManagedRegion>, usize), VmmError> {
        let len_u64 = u64::try_from(len).map_err(|_| map_err("access length exceeds u64"))?;
        let access_end = gpa
            .0
            .checked_add(len_u64)
            .ok_or_else(|| map_err(format!("GPA overflow at {:#x} + {:#x}", gpa.0, len_u64)))?;
        let idx = self.regions.partition_point(|r| r.gpa.0 <= gpa.0);
        if idx > 0 {
            let region = &self.regions[idx - 1];
            if gpa.0 < region.end() && access_end <= region.end() {
                let offset = usize::try_from(gpa.0 - region.gpa.0)
                    .map_err(|_| map_err("region offset exceeds usize"))?;
                return Ok((region, offset));
            }
        }
        Err(map_err(format!(
            "unmapped guest GPA range [{:#x}..{:#x})",
            gpa.0, access_end
        )))
    }
}

fn validate_against_layout(
    layout: &MemoryLayout,
    existing: &[Arc<ManagedRegion>],
    gpa: Gpa,
    len: u64,
    kind: AddressRangeKind,
) -> Result<(), VmmError> {
    let page = PAGE_SIZE as u64;
    if !gpa.0.is_multiple_of(page) || !len.is_multiple_of(page) {
        return Err(map_err(format!(
            "region [{:#x}, len={:#x}) must be 4 KiB page aligned",
            gpa.0, len
        )));
    }
    let end = gpa
        .0
        .checked_add(len)
        .ok_or_else(|| map_err("region GPA overflow"))?;

    // Build an AddressSpacePlan checking non-overlap with existing regions + reserved layout windows.
    let mut ranges: Vec<AddressRange> = existing
        .iter()
        .map(|r| AddressRange {
            kind: r.kind,
            start: r.gpa.0,
            size: r.len,
        })
        .collect();
    ranges.push(AddressRange {
        kind,
        start: gpa.0,
        size: len,
    });

    // Always validate disjointness against all existing regions first.
    AddressSpacePlan {
        ranges: ranges.clone(),
    }
    .validate()
    .map_err(|e| map_err(format!("region overlap: {e}")))?;

    match kind {
        AddressRangeKind::Ram => {
            // RAM must sit strictly in [0..low_ram_limit) or >= high_ram_base, never inside MMIO/ECAM.
            let in_low = layout.low_ram_limit > 0 && end <= layout.low_ram_limit;
            let in_high = gpa.0 >= layout.high_ram_base;
            if !in_low && !in_high {
                return Err(map_err(format!(
                    "RAM region [{:#x}..{:#x}) violates layout (low_limit={:#x}, high_base={:#x})",
                    gpa.0, end, layout.low_ram_limit, layout.high_ram_base
                )));
            }
            let mut plan_ranges = vec![
                AddressRange {
                    kind: AddressRangeKind::PciMmio32,
                    start: layout.pci_mmio32_base,
                    size: layout.pci_mmio32_size,
                },
                AddressRange {
                    kind: AddressRangeKind::PcieEcam,
                    start: layout.pcie_ecam_base,
                    size: layout.pcie_ecam_size,
                },
                AddressRange {
                    kind: AddressRangeKind::Ram,
                    start: gpa.0,
                    size: len,
                },
            ];
            for r in existing {
                if r.kind == AddressRangeKind::Ram {
                    plan_ranges.push(AddressRange {
                        kind: r.kind,
                        start: r.gpa.0,
                        size: r.len,
                    });
                }
            }
            AddressSpacePlan {
                ranges: plan_ranges,
            }
            .validate()
            .map_err(|e| map_err(format!("RAM violates AddressSpacePlan: {e}")))?;
        }
        AddressRangeKind::SharedPool => {
            // Shared Pool slices may live inside BAR2 (PciMmio32) or above high RAM, never inside ECAM.
            AddressSpacePlan {
                ranges: vec![
                    AddressRange {
                        kind: AddressRangeKind::PcieEcam,
                        start: layout.pcie_ecam_base,
                        size: layout.pcie_ecam_size,
                    },
                    AddressRange {
                        kind: AddressRangeKind::SharedPool,
                        start: gpa.0,
                        size: len,
                    },
                ],
            }
            .validate()
            .map_err(|e| map_err(format!("SharedPool overlaps ECAM: {e}")))?;
        }
        _ => {}
    }
    Ok(())
}

/// Snapshot-swapped, lease-tracked guest physical memory manager.
pub struct GuestMemoryManager {
    layout: MemoryLayout,
    next_id: AtomicU64,
    writer_lock: Mutex<()>,
    observer: OnceLock<Arc<dyn MappingObserver>>,
    snapshot: RwLock<Arc<MemorySnapshot>>,
    retiring: Mutex<HashMap<RegionId, Arc<ManagedRegion>>>,
}

impl GuestMemoryManager {
    pub fn empty(layout: MemoryLayout) -> Result<Self, VmmError> {
        layout.validate()?;
        Ok(Self {
            layout,
            next_id: AtomicU64::new(1),
            writer_lock: Mutex::new(()),
            observer: OnceLock::new(),
            snapshot: RwLock::new(Arc::new(MemorySnapshot {
                regions: Vec::new(),
                total_ram_bytes: 0,
            })),
            retiring: Mutex::new(HashMap::new()),
        })
    }

    /// Allocates `ram_bytes` of zeroed page-aligned memory and maps low/high RAM per `layout`.
    pub fn new_ram(layout: MemoryLayout, ram_bytes: u64) -> Result<Self, VmmError> {
        let size_usize =
            usize::try_from(ram_bytes).map_err(|_| map_err("ram_bytes exceeds host usize"))?;
        let backing: Arc<dyn MemoryBacking> = Arc::new(AlignedBacking::allocate(size_usize)?);
        Self::from_layout_and_backing(layout, backing)
    }

    /// Maps an existing [`MemoryBacking`] into low and high RAM windows per `layout`.
    pub fn from_layout_and_backing(
        layout: MemoryLayout,
        backing: Arc<dyn MemoryBacking>,
    ) -> Result<Self, VmmError> {
        let translator = RamGpaTranslator::new(layout, backing.len() as u64)?;
        let mgr = Self::empty(layout)?;
        let (low, high) = (translator.low_ram_bytes(), translator.high_ram_bytes());
        let ram_windows = [
            (Gpa(0), 0usize, low),
            (Gpa(layout.high_ram_base), low as usize, high),
        ];
        for (gpa, slice_off, len) in ram_windows {
            if len > 0 {
                mgr.map_region_slice(
                    gpa,
                    Arc::clone(&backing),
                    slice_off,
                    len,
                    AddressRangeKind::Ram,
                    MemoryProt::RWX,
                    true,
                )?;
            }
        }
        Ok(mgr)
    }

    pub fn layout(&self) -> MemoryLayout {
        self.layout
    }

    fn load_snapshot(&self) -> Result<Arc<MemorySnapshot>, VmmError> {
        self.snapshot
            .read()
            .map(|g| Arc::clone(&g))
            .map_err(|_| map_err("memory snapshot lock poisoned"))
    }

    fn publish_regions(
        &self,
        mut regions: Vec<Arc<ManagedRegion>>,
        removed: &[RegionId],
        added: &[Arc<ManagedRegion>],
        transaction: Option<Box<dyn MappingTransaction + '_>>,
    ) -> Result<(), VmmError> {
        regions.sort_by_key(|r| r.gpa.0);
        let total_ram_bytes = regions
            .iter()
            .filter(|r| r.kind == AddressRangeKind::Ram)
            .map(|r| r.len)
            .sum();
        let mut transaction = transaction;
        if let Some(tx) = &mut transaction {
            tx.apply(removed, observer::pin(added)?)?;
        }
        let mut slot = self
            .snapshot
            .write()
            .map_err(|_| map_err("memory snapshot lock poisoned"))?;
        if !removed.is_empty() {
            for r in &slot.regions {
                if removed.contains(&r.id) {
                    r.retired.store(true, Ordering::SeqCst);
                }
            }
        }
        *slot = Arc::new(MemorySnapshot {
            regions,
            total_ram_bytes,
        });
        drop(slot);
        if let Some(tx) = transaction {
            tx.commit();
        }
        Ok(())
    }

    /// Maps a page-aligned, layout-validated, non-overlapping sub-slice of `backing` at `gpa`.
    #[allow(clippy::too_many_arguments)]
    pub fn map_region_slice(
        &self,
        gpa: Gpa,
        backing: Arc<dyn MemoryBacking>,
        backing_slice_offset: usize,
        len: u64,
        kind: AddressRangeKind,
        prot: MemoryProt,
        track_dirty: bool,
    ) -> Result<RegionId, VmmError> {
        let _writer = self
            .writer_lock
            .lock()
            .map_err(|_| map_err("memory writer lock poisoned"))?;
        let current = self.load_snapshot()?;
        let region = self.build_region(
            &current.regions,
            gpa,
            backing,
            backing_slice_offset,
            len,
            kind,
            prot,
            track_dirty,
        )?;
        let id = region.id;
        let mut regions = current.regions.clone();
        regions.push(region.clone());
        self.publish_regions(regions, &[], &[region], self.begin_update()?)?;
        Ok(id)
    }

    #[allow(clippy::too_many_arguments)]
    fn build_region(
        &self,
        existing: &[Arc<ManagedRegion>],
        gpa: Gpa,
        backing: Arc<dyn MemoryBacking>,
        backing_slice_offset: usize,
        len: u64,
        kind: AddressRangeKind,
        prot: MemoryProt,
        track_dirty: bool,
    ) -> Result<Arc<ManagedRegion>, VmmError> {
        if len == 0 {
            return Err(map_err("cannot map zero-sized region"));
        }
        let len_usize = usize::try_from(len).map_err(|_| map_err("region len exceeds usize"))?;
        let slice_end = backing_slice_offset
            .checked_add(len_usize)
            .ok_or_else(|| map_err("backing slice offset overflow"))?;
        if slice_end > backing.len() {
            return Err(map_err(format!(
                "backing slice [{backing_slice_offset}..{slice_end}) exceeds len {}",
                backing.len()
            )));
        }

        validate_against_layout(&self.layout, existing, gpa, len, kind)?;

        let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        Ok(Arc::new(ManagedRegion {
            id,
            gpa,
            len,
            kind,
            prot,
            track_dirty,
            backing,
            backing_slice_offset,
            active_leases: AtomicUsize::new(0),
            retired: AtomicBool::new(false),
            drain_lock: Mutex::new(()),
            drain_cv: Condvar::new(),
        }))
    }

    /// Maps a validated 2 MiB-aligned `reims-graphics-pci` Shared Pool slice.
    pub fn map_shared_pool_slice(
        &self,
        slice: SharedPoolSlice,
        backing: Arc<dyn MemoryBacking>,
        backing_slice_offset: usize,
        prot: MemoryProt,
    ) -> Result<RegionId, VmmError> {
        slice.validate()?;
        self.map_region_slice(
            slice.gpa,
            backing,
            backing_slice_offset,
            slice.length,
            AddressRangeKind::SharedPool,
            prot,
            false,
        )
    }

    /// Unmaps `id` from future lookups and waits up to `timeout` for all active leases to drop.
    ///
    /// **Ordering contract**: Callers MUST call `HypervisorVm::unmap_region` BEFORE invoking
    /// `unmap_region_and_wait` so vCPUs can no longer access the host backing once leases drain.
    /// If the wait times out, the region remains tracked in retiring state so the caller may
    /// safely retry `unmap_region_and_wait(id, ...)` until all leases have dropped.
    pub fn unmap_region_and_wait(&self, id: RegionId, timeout: Duration) -> Result<(), VmmError> {
        let target = {
            let _writer = self
                .writer_lock
                .lock()
                .map_err(|_| map_err("memory writer lock poisoned"))?;
            let existing_retiring = self
                .retiring
                .lock()
                .map_err(|_| map_err("retiring map lock poisoned"))?
                .get(&id)
                .cloned();
            if let Some(region) = existing_retiring {
                region
            } else {
                let current = self.load_snapshot()?;
                let pos = current
                    .regions
                    .iter()
                    .position(|r| r.id == id)
                    .ok_or_else(|| map_err(format!("unknown region {}", id.0)))?;
                let mut regions = current.regions.clone();
                let removed = regions.remove(pos);
                let mut retiring = self
                    .retiring
                    .lock()
                    .map_err(|_| map_err("retiring map lock poisoned"))?;
                self.publish_regions(regions, &[id], &[], self.begin_update()?)?;
                retiring.insert(id, Arc::clone(&removed));
                removed
            }
        };
        target.retire_and_wait(timeout)?;
        self.retiring
            .lock()
            .map_err(|_| map_err("retiring map lock poisoned"))?
            .remove(&id);
        Ok(())
    }

    /// Acquires a pinned [`RegionLease`] covering `[gpa..gpa+len)`.
    pub fn acquire_lease(&self, gpa: Gpa, len: usize) -> Result<RegionLease, VmmError> {
        let snap = self.load_snapshot()?;
        let (region, offset) = snap.find(gpa, len)?;
        region.try_acquire(offset, len)
    }

    /// Exports active region descriptors for `unsafe fn HypervisorVm::map_region`.
    /// Callers MUST unmap from the hypervisor before calling `unmap_region_and_wait`.
    pub fn host_mappings(&self) -> Result<Vec<(RegionId, Gpa, HostMapping)>, VmmError> {
        let snap = self.load_snapshot()?;
        Ok(snap
            .regions
            .iter()
            .map(|r| (r.id, r.gpa, r.host_mapping()))
            .collect())
    }
}

impl GuestMemory for GuestMemoryManager {
    fn ram_size(&self) -> u64 {
        self.load_snapshot().map(|s| s.total_ram_bytes).unwrap_or(0)
    }

    fn read_gpa(&self, gpa: Gpa, dst: &mut [u8]) -> Result<(), VmmError> {
        if dst.is_empty() {
            return Ok(());
        }
        self.acquire_lease(gpa, dst.len())?.read(0, dst)
    }

    fn write_gpa(&self, gpa: Gpa, src: &[u8]) -> Result<(), VmmError> {
        if src.is_empty() {
            return Ok(());
        }
        self.acquire_lease(gpa, src.len())?.write(0, src)
    }

    fn load_u16_atomic(&self, gpa: Gpa) -> Result<u16, VmmError> {
        let lease = self.acquire_lease(gpa, 2)?;
        if !lease.region.prot.read {
            return Err(map_err("region is not readable"));
        }
        // SAFETY: `lease` pins `[0..2)` in readable guest memory; `guest_load_u16_acquire` uses
        // the single shared opaque x86-64 load primitive (no mixed-size Rust atomic UB).
        Ok(unsafe { guest_load_u16_acquire(lease.host_ptr()) })
    }

    fn store_u16_atomic(&self, gpa: Gpa, val: u16) -> Result<(), VmmError> {
        let lease = self.acquire_lease(gpa, 2)?;
        if !lease.region.prot.write {
            return Err(map_err("region is not writable"));
        }
        // SAFETY: `lease` pins `[0..2)` in writable guest memory; `guest_store_u16_release` uses
        // the single shared opaque x86-64 store primitive (no mixed-size Rust atomic UB).
        unsafe { guest_store_u16_release(lease.host_ptr(), val) };
        Ok(())
    }

    fn pin_range(&self, gpa: Gpa, len: usize) -> Result<PinnedGuestSlice, VmmError> {
        self.acquire_lease(gpa, len)?.into_pinned_slice()
    }
}
