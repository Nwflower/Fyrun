// SPDX-License-Identifier: GPL-3.0-only
// Unit tests for WHP GPA mapping transactions, lease pinning, and partition close lifecycle.
#![cfg(test)]

use super::*;
use crate::abi::AT_SHARED;
use crate::whp;
use fyrun_memory::{AlignedBacking, GuestMemoryManager};
use fyrun_types::{Gpa, MemoryLayout, MemoryProt};
use std::time::Duration;

static WHP_SERIAL: Mutex<()> = Mutex::new(());

fn require_whp() -> Option<MutexGuard<'static, ()>> {
    if let Err(err) = whp::check_present() {
        eprintln!("SKIP: {err}");
        return None;
    }
    Some(WHP_SERIAL.lock().unwrap_or_else(|p| p.into_inner()))
}

#[test]
fn bar_move_holds_cpu_and_exit_gates_then_stops_on_partial_failure() {
    let Some(_whp) = require_whp() else {
        return;
    };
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
    let Some(_whp) = require_whp() else {
        return;
    };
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
    let Some(_whp) = require_whp() else {
        return;
    };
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
    mapper.close().unwrap();
}

#[test]
fn failed_partition_close_leaks_all_mappings_and_refuses_unmap() {
    let Some(_whp) = require_whp() else {
        return;
    };
    fn fail_delete(
        raw: windows_sys::Win32::System::Hypervisor::WHV_PARTITION_HANDLE,
    ) -> Result<(), VmmError> {
        // Release the OS partition handle in the test process while exercising the
        // exact failure path where `WHvDeletePartition` returns an error.
        // SAFETY: `raw` is exclusively owned by the test partition being closed.
        let _ = unsafe { windows_sys::Win32::System::Hypervisor::WHvDeletePartition(raw) };
        Err(VmmError::HypervisorOp {
            op: "WHvDeletePartition",
            detail: "injected delete failure".into(),
        })
    }

    let base = 1 << 36;
    let low_size = AT_SHARED + shared::SIZE;
    let low = Arc::new(whp::allocate_low(low_size).unwrap());
    let weak_low = Arc::downgrade(&low);
    let mut partition = Partition::new(1).unwrap();
    partition.set_close_hook(fail_delete);
    let mapper = Arc::new(Mapper::new(partition, low, base, 1, Span::default()));
    mapper.map_low(low_size).unwrap();

    let mem = GuestMemoryManager::empty(MemoryLayout::vmapple_arm64()).unwrap();
    mem.set_mapping_observer(mapper.clone()).unwrap();
    let backing = Arc::new(AlignedBacking::allocate(65536).unwrap());
    let weak_backing = Arc::downgrade(&backing);
    let id = mem
        .map_region_slice(
            Gpa(0x8000_0000),
            backing,
            0,
            65536,
            AddressRangeKind::PciMmio32,
            MemoryProt::RW,
            false,
        )
        .unwrap();

    let err = mapper.close().unwrap_err();
    assert!(err.to_string().contains("injected delete failure"), "{err}");
    // Repeated close and post-failure unmaps must report the fatal close failure.
    assert!(mapper.close().is_err());
    assert!(mem.unmap_region_and_wait(id, Duration::ZERO).is_err());
    assert!(!mapper.enter_whp(0, &AtomicBool::new(false)));

    drop(mem);
    drop(mapper);
    // Both the low memory allocation and pinned guest backing must stay leaked.
    assert!(weak_low.upgrade().is_some());
    assert!(weak_backing.upgrade().is_some());
}

#[test]
fn successful_partition_close_allows_teardown_unmap_and_rejects_new_maps() {
    let Some(_whp) = require_whp() else {
        return;
    };
    let base = 1 << 36;
    let low_size = AT_SHARED + shared::SIZE;
    let low = Arc::new(whp::allocate_low(low_size).unwrap());
    let weak_low = Arc::downgrade(&low);
    let mapper = Arc::new(Mapper::new(
        Partition::new(1).unwrap(),
        low,
        base,
        1,
        Span::default(),
    ));
    mapper.map_low(low_size).unwrap();
    let mem = GuestMemoryManager::empty(MemoryLayout::vmapple_arm64()).unwrap();
    mem.set_mapping_observer(mapper.clone()).unwrap();
    let backing = Arc::new(AlignedBacking::allocate(65536).unwrap());
    let weak_backing = Arc::downgrade(&backing);
    let id = mem
        .map_region_slice(
            Gpa(0x8000_0000),
            backing,
            0,
            65536,
            AddressRangeKind::PciMmio32,
            MemoryProt::RW,
            false,
        )
        .unwrap();

    mapper.close().unwrap();
    assert!(!mapper.enter_whp(0, &AtomicBool::new(false)));
    // Device teardown (e.g. GPU pool close) unmaps regions after clean partition deletion.
    mem.unmap_region_and_wait(id, Duration::ZERO).unwrap();
    assert!(weak_backing.upgrade().is_none());

    // New guest memory mappings must still be rejected after partition deletion.
    let extra = Arc::new(AlignedBacking::allocate(65536).unwrap());
    let map_err = mem
        .map_region_slice(
            Gpa(0x8100_0000),
            extra,
            0,
            65536,
            AddressRangeKind::PciMmio32,
            MemoryProt::RW,
            false,
        )
        .unwrap_err();
    assert!(
        map_err
            .to_string()
            .contains("cannot map guest memory after partition close"),
        "{map_err}"
    );

    drop(mem);
    drop(mapper);
    assert!(weak_low.upgrade().is_none());
}

#[test]
fn early_return_closes_partition_and_leaks_on_delete_failure() {
    let Some(_whp) = require_whp() else {
        return;
    };
    fn fail_delete(
        raw: windows_sys::Win32::System::Hypervisor::WHV_PARTITION_HANDLE,
    ) -> Result<(), VmmError> {
        // SAFETY: `raw` is exclusively owned by the test partition being closed.
        let _ = unsafe { windows_sys::Win32::System::Hypervisor::WHvDeletePartition(raw) };
        Err(VmmError::HypervisorOp {
            op: "WHvDeletePartition",
            detail: "early-return delete failure".into(),
        })
    }

    let base = 1 << 36;
    let low_size = AT_SHARED + shared::SIZE;
    let low = Arc::new(whp::allocate_low(low_size).unwrap());
    let weak_low = Arc::downgrade(&low);
    let mut partition = Partition::new(1).unwrap();
    partition.set_close_hook(fail_delete);
    let mapper = Arc::new(Mapper::new(partition, low, base, 1, Span::default()));

    let err = crate::run_with_mapper(&mapper, || -> Result<(), VmmError> {
        mapper.map_low(low_size)?;
        Err(VmmError::Device("injected init_vcpus early failure".into()))
    })
    .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("injected init_vcpus early failure"), "{msg}");
    assert!(msg.contains("early-return delete failure"), "{msg}");
    drop(mapper);
    assert!(weak_low.upgrade().is_some());
}
