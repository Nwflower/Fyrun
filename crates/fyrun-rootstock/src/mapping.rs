// SPDX-License-Identifier: GPL-3.0-only
// FyRun Rootstock Monitor host wiring (adapted from local lab commit
// be8b8eec21cbe3b808b4ed57fe3445874d5d7dcc; lab prototype referenced
// qemu-reims-vgpu accel/rootstock commit c1e550be190bddbf69fcaed5217f54ed2223f513,
// original SPDX: GPL-2.0-or-later; no QEMU source copied).

//! Transactional WHP GPA mappings, pinned region leases, and `MonitorShared.plain` publication.

use crate::abi::{self, Span, shared};
use crate::inhibit::{InhibitGate, InhibitGuard};
use crate::whp::{Low, Partition};
use fyrun_memory::{MappingObserver, MappingTransaction, RegionId, RegionLease};
use fyrun_types::{AddressRangeKind, VmmError};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use std::sync::{Arc, Mutex, MutexGuard};

const FOUR_GIB: u64 = 4 << 30;
const PLAIN_ALIGN: u64 = 64 * 1024;

#[derive(Clone, Copy)]
struct Piece {
    whp_at: u64,
    len: u64,
    host_offset: usize,
    plain: bool,
}

struct Slot {
    // `Mapper::partition` is declared before `Mapper::slots`, so `WHvDeletePartition`
    // always runs before any pinned `RegionLease` drops—even after rollback or teardown errors.
    pin: Arc<RegionLease>,
    at: u64,
    size: u64,
    readonly: bool,
    plain: bool,
}

/// Bridges `GuestMemoryManager` regions into WHP and updates `MonitorShared.plain`.
pub(crate) struct Mapper {
    // Field drop order is safety-critical: `partition` MUST drop before `low` and `slots`.
    pub(crate) partition: Partition,
    low: Arc<Low>,
    low_base: u64,
    cpus: u32,
    firmware: Span,
    ready: AtomicBool,
    stopped: AtomicBool,
    gate: InhibitGate,
    slots: Mutex<Vec<Slot>>,
    pub(crate) map_ops: AtomicU64,
    pub(crate) unmap_ops: AtomicU64,
    pub(crate) plain_updates: AtomicU64,
}

impl Mapper {
    pub(crate) fn new(
        partition: Partition,
        low: Arc<Low>,
        low_base: u64,
        cpus: u32,
        firmware: Span,
    ) -> Self {
        Self {
            partition,
            low,
            low_base,
            cpus,
            firmware,
            ready: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            gate: InhibitGate::new(cpus),
            slots: Mutex::new(Vec::new()),
            map_ops: AtomicU64::new(0),
            unmap_ops: AtomicU64::new(0),
            plain_updates: AtomicU64::new(0),
        }
    }

    pub(crate) fn low_base(&self) -> u64 {
        self.low_base
    }

    pub(crate) fn is_ready(&self) -> bool {
        self.ready.load(Acquire)
    }

    pub(crate) fn mark_ready(&self) {
        self.ready.store(true, Release);
    }

    pub(crate) fn mark_stopped(&self) {
        self.stopped.store(true, Release);
        self.gate.wake_all();
    }

    pub(crate) fn fail(&self, reason: impl Into<String>) {
        self.gate.fail(reason);
    }

    pub(crate) fn failure(&self) -> Option<&str> {
        self.gate.failure()
    }

    pub(crate) fn enter_whp(&self, index: u32, stop: &AtomicBool) -> bool {
        self.gate.enter(index, stop)
    }

    pub(crate) fn leave_whp(&self, index: u32) {
        self.gate.leave(index);
    }

    /// Cancels every vCPU currently executing inside WHP (used when pausing).
    pub(crate) fn cancel_running(&self) -> Result<(), VmmError> {
        self.gate.cancel_active(|cpu| self.partition.cancel(cpu))
    }

    /// Serializes exit classification with WHP updates without taking the memory manager write lock.
    pub(crate) fn is_memory(&self, gpa: u64, write: bool) -> Result<bool, VmmError> {
        let slots = self.slots.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(err) = self.gate.failure() {
            return Err(VmmError::MemoryMap(err.to_owned()));
        }
        Ok(slots
            .iter()
            .any(|s| gpa.wrapping_sub(s.at) < s.size && !(write && s.readonly)))
    }

    fn split_pieces(
        &self,
        arm: u64,
        len: u64,
        kind: AddressRangeKind,
        readonly: bool,
    ) -> Vec<Piece> {
        let mut out = Vec::with_capacity(2);
        let low = if arm < FOUR_GIB {
            len.min(FOUR_GIB - arm)
        } else {
            0
        };
        if low > 0 {
            let plain =
                !readonly && !matches!(kind, AddressRangeKind::Ram | AddressRangeKind::Firmware);
            out.push(Piece {
                whp_at: self.low_base + arm,
                len: low,
                host_offset: 0,
                plain,
            });
        }
        if len > low {
            out.push(Piece {
                whp_at: arm + low,
                len: len - low,
                host_offset: low as usize,
                plain: false,
            });
        }
        out
    }

    /// Publishes writable device-memory spans below 4 GiB to `MonitorShared.plain`.
    fn tell_plain(&self, slots: &[Slot]) -> Result<(), VmmError> {
        let mut now = [[0u64; 2]; shared::PLAIN_COUNT];
        let mut n = 0usize;
        let fw_end = self.firmware.at.saturating_add(self.firmware.len);
        for s in slots {
            if s.size == 0 || !s.plain || s.at < self.low_base {
                continue;
            }
            let arm_start = s.at - self.low_base;
            let start = arm_start.next_multiple_of(PLAIN_ALIGN);
            let end = (arm_start + s.size) & !(PLAIN_ALIGN - 1);
            if start >= end || (start < fw_end && self.firmware.at < end) {
                continue;
            }
            if n < now.len() {
                now[n] = [start, end - start];
                n += 1;
            }
        }
        let mut changed = false;
        for (i, &[at, len]) in now.iter().enumerate() {
            let off = shared::PLAIN + (i as u64) * 16;
            if self.low.word(off).load(Relaxed) != at || self.low.word(off + 8).load(Relaxed) != len
            {
                changed = true;
            }
        }
        if !changed {
            return Ok(());
        }
        for (i, &[at, len]) in now.iter().enumerate() {
            let off = shared::PLAIN + (i as u64) * 16;
            self.low.word(off).store(at, Relaxed);
            self.low.word(off + 8).store(len, Relaxed);
        }
        self.low.word(shared::PLAIN_CHANGES).fetch_add(1, Release);
        self.plain_updates.fetch_add(1, Relaxed);
        if self.is_ready() && !self.stopped.load(Acquire) {
            for cpu in 0..self.cpus {
                self.partition.interrupt(cpu, abi::VECTOR)?;
            }
        }
        Ok(())
    }

    fn map_region(
        &self,
        kind: AddressRangeKind,
        lease: RegionLease,
        slots: &mut Vec<Slot>,
    ) -> Result<(), VmmError> {
        if let Some(err) = self.gate.failure() {
            return Err(VmmError::MemoryMap(err.to_owned()));
        }
        let at = lease.gpa().0;
        let len = lease.len() as u64;
        if at.checked_add(len).is_none_or(|end| end > self.low_base) {
            return Err(VmmError::MemoryMap(format!(
                "region at {at:#x}, size {len:#x} exceeds guest PA limit {:#x}",
                self.low_base
            )));
        }
        let readonly = !lease.prot().write;
        let pieces = self.split_pieces(at, len, kind, readonly);
        let pin = Arc::new(lease);
        let first = slots.len();
        slots.reserve(pieces.len());
        for p in pieces {
            let host = pin.host_ptr().wrapping_add(p.host_offset);
            // SAFETY: Each piece lies inside `pin`'s leased host slice. Its `Slot` holds a clone
            // of `pin` until unmap succeeds or `Partition::drop` deletes the partition.
            if let Err(e) = unsafe { self.partition.map(host, p.whp_at, p.len, readonly) } {
                while slots.len() > first {
                    let Some(s) = slots.last() else { break };
                    if let Err(undo) = self.partition.unmap(s.at, s.size) {
                        self.gate.fail(format!("{e}, rollback failed: {undo}"));
                        break;
                    }
                    slots.pop();
                    self.unmap_ops.fetch_add(1, Relaxed);
                }
                return Err(e);
            }
            slots.push(Slot {
                pin: Arc::clone(&pin),
                at: p.whp_at,
                size: p.len,
                readonly,
                plain: p.plain,
            });
            self.map_ops.fetch_add(1, Relaxed);
        }
        Ok(())
    }

    fn unmap_region(&self, id: RegionId, slots: &mut Vec<Slot>) -> Result<(), VmmError> {
        if !slots.iter().any(|s| s.pin.region_id() == id) {
            return Err(VmmError::MemoryMap(format!("missing mapping {id:?}")));
        }
        while let Some(i) = slots.iter().position(|s| s.pin.region_id() == id) {
            let s = &slots[i];
            self.partition.unmap(s.at, s.size)?;
            slots.remove(i);
            self.unmap_ops.fetch_add(1, Relaxed);
        }
        Ok(())
    }
}

// Drop order: `Update::drop` records permanent failure first if uncommitted, then `slots`
// releases exit classification, and finally `barrier` lifts vCPU inhibition.
struct Update<'a> {
    slots: MutexGuard<'a, Vec<Slot>>,
    _barrier: InhibitGuard<'a>,
    mapper: &'a Mapper,
    committed: bool,
}

impl Drop for Update<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.mapper.fail("mapping transaction aborted");
        }
    }
}

impl MappingObserver for Mapper {
    fn begin(&self) -> Result<Box<dyn MappingTransaction + '_>, VmmError> {
        if let Some(err) = self.gate.failure() {
            return Err(VmmError::MemoryMap(err.to_owned()));
        }
        let barrier = self.gate.inhibit(|cpu| self.partition.cancel(cpu))?;
        Ok(Box::new(Update {
            slots: self.slots.lock().unwrap_or_else(|p| p.into_inner()),
            _barrier: barrier,
            mapper: self,
            committed: false,
        }))
    }
}

impl MappingTransaction for Update<'_> {
    fn apply(
        &mut self,
        removed: &[RegionId],
        added: Vec<(AddressRangeKind, RegionLease)>,
    ) -> Result<(), VmmError> {
        let result = (|| {
            for &id in removed {
                self.mapper.unmap_region(id, &mut self.slots)?;
            }
            for (kind, lease) in added {
                self.mapper.map_region(kind, lease, &mut self.slots)?;
            }
            self.mapper.tell_plain(&self.slots)
        })();
        if let Err(err) = result {
            self.mapper.fail(err.to_string());
            return Err(err);
        }
        Ok(())
    }

    fn commit(mut self: Box<Self>) {
        self.committed = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::AT_SHARED;
    use crate::whp;
    use fyrun_memory::{AlignedBacking, GuestMemoryManager};
    use fyrun_types::{Gpa, MemoryLayout, MemoryProt};
    use std::time::Duration;

    fn require_whp() -> bool {
        if let Err(err) = whp::check_present() {
            eprintln!("SKIP: {err}");
            return false;
        }
        true
    }

    #[test]
    fn bar_move_holds_cpu_and_exit_gates_then_stops_on_partial_failure() {
        if !require_whp() {
            return;
        }
        let base = 1 << 36;
        let mapper = Arc::new(Mapper::new(
            Partition::new(1).unwrap(),
            Arc::new(whp::allocate_low(AT_SHARED + shared::SIZE).unwrap()),
            base,
            1,
            Span::default(),
        ));
        let mem = GuestMemoryManager::empty(MemoryLayout::vmapple_arm64()).unwrap();
        mem.set_mapping_observer(mapper.clone()).unwrap();
        let first = Gpa(0x8000_0000);
        let second = Gpa(0x9000_0000);
        let backing = Arc::new(AlignedBacking::allocate(65536).unwrap());
        let mut id = mem
            .map_region_slice(
                first,
                backing.clone(),
                0,
                65536,
                AddressRangeKind::PciMmio32,
                MemoryProt::RW,
                false,
            )
            .unwrap();
        let dma = mem.acquire_lease(first, 1).unwrap();
        mem.with_bar_update(|batch| {
            let batch = batch.unwrap();
            batch.remove(id)?;
            assert!(mapper.slots.try_lock().is_err());
            assert_eq!(mapper.gate.inhibitor_count(), 1);
            assert!(mem.acquire_lease(first, 1).is_ok());
            id = batch.map(second, backing.clone(), false)?;
            assert!(mem.acquire_lease(second, 1).is_err());
            Ok(())
        })
        .unwrap();
        assert_eq!(mapper.gate.inhibitor_count(), 0);
        assert_eq!(mapper.low.word(shared::PLAIN_CHANGES).load(Acquire), 2);
        assert_eq!(mapper.low.word(shared::PLAIN).load(Acquire), second.0);
        assert_eq!(
            mem.acquire_lease(second, 1).unwrap().host_va(),
            dma.host_va()
        );
        assert!(!mapper.is_memory(base + first.0, true).unwrap());
        assert!(mapper.is_memory(base + second.0, true).unwrap());

        // WHP unmaps the old BAR before the out-of-range replacement fails.
        let result = mem.with_bar_update(|batch| {
            let batch = batch.unwrap();
            batch.remove(id)?;
            batch.map(Gpa(base), backing, false)?;
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(mapper.unmap_ops.load(Relaxed), 2);
        assert!(mapper.failure().is_some());
        assert!(!mapper.enter_whp(0, &AtomicBool::new(false)));
        assert!(mapper.is_memory(base + second.0, true).is_err());
        assert_eq!(mem.acquire_lease(second, 1).unwrap().region_id(), id);
    }

    #[test]
    fn whp_slot_pins_until_unmap_then_drains_and_republishes_plain() {
        if !require_whp() {
            return;
        }
        let base = 1 << 36;
        let gpa = Gpa(0x8000_0000);
        let mapper = Arc::new(Mapper::new(
            Partition::new(1).unwrap(),
            Arc::new(whp::allocate_low(AT_SHARED + shared::SIZE).unwrap()),
            base,
            1,
            Span::default(),
        ));
        let mem = GuestMemoryManager::empty(MemoryLayout::vmapple_arm64()).unwrap();
        mem.set_mapping_observer(mapper.clone()).unwrap();
        let backing = Arc::new(AlignedBacking::allocate(65536).unwrap());
        let weak = Arc::downgrade(&backing);
        let id = mem
            .map_region_slice(
                gpa,
                backing,
                0,
                65536,
                AddressRangeKind::PciMmio32,
                MemoryProt::RW,
                false,
            )
            .unwrap();
        assert!(mapper.is_memory(base + gpa.0, true).unwrap());
        assert_eq!(mapper.low.word(shared::PLAIN_CHANGES).load(Acquire), 1);
        assert_eq!(mapper.low.word(shared::PLAIN).load(Relaxed), gpa.0);
        let dma = mem.acquire_lease(gpa, 1).unwrap();
        assert!(mem.unmap_region_and_wait(id, Duration::ZERO).is_err());
        assert!(!mapper.is_memory(base + gpa.0, false).unwrap());
        assert_eq!(mapper.low.word(shared::PLAIN_CHANGES).load(Acquire), 2);
        assert_eq!(mapper.low.word(shared::PLAIN).load(Relaxed), 0);
        assert!(weak.upgrade().is_some());
        drop(dma);
        mem.unmap_region_and_wait(id, Duration::ZERO).unwrap();
        assert!(weak.upgrade().is_none());
        assert_eq!(mapper.unmap_ops.load(Relaxed), 1);
    }

    #[test]
    fn uncommitted_transaction_drop_permanently_halts_mapper() {
        if !require_whp() {
            return;
        }
        let base = 1 << 36;
        let mapper = Mapper::new(
            Partition::new(1).unwrap(),
            Arc::new(whp::allocate_low(AT_SHARED + shared::SIZE).unwrap()),
            base,
            1,
            Span::default(),
        );
        let tx = mapper.begin().unwrap();
        drop(tx);
        assert!(mapper.failure().is_some());
        assert!(!mapper.enter_whp(0, &AtomicBool::new(false)));
        assert!(mapper.is_memory(base, false).is_err());
        assert!(mapper.begin().is_err());
    }
}
