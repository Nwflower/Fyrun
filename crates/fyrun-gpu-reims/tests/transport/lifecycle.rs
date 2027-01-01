use crate::common::*;
use fyrun_core::vmstate::VmStateManager;
use fyrun_gpu_reims::*;
use fyrun_types::*;
use std::io::Cursor;
use std::sync::{Arc, atomic::Ordering};
use std::time::{Duration, Instant};

#[test]
fn b6_dirty_clear_overlap_stop_remap_and_contention() {
    let r = Rig::new();
    r.enable();
    let t = r.hv.token(REGION);
    let a = ScanoutSpan {
        bar: ScanoutBar::Region,
        offset: 4097,
        length: 65 * 4096,
    };
    let b = ScanoutSpan {
        offset: 66 * 4096 + 100,
        length: 100,
        ..a
    };
    let check = |i, span| r.mock.host().scanout_written(i, Some(span));
    assert!(check(0, a));
    assert_eq!(r.hv.calls().last(), Some(&Call::Dirty(t, 4096, 66 * 4096)));
    assert!(!check(0, a));
    assert!(check(1, b));
    assert!(!check(1, b));
    r.hv.pages.lock().unwrap().insert((t, 66));
    assert!(check(0, a));
    assert!(!check(0, a));
    assert!(check(1, b));
    assert!(!check(1, b));
    r.hv.pages.lock().unwrap().insert((t, 1));
    assert!(check(0, a));
    assert!(!check(1, b));
    *r.hv.nested.lock().unwrap() = Some(b);
    assert!(!check(0, a));
    r.hv.fail_query.store(true, Ordering::SeqCst);
    assert!(check(0, a));
    assert!(check(1, b));
    r.mock.host().scanout_written(0, None);
    assert!(check(0, a));
    assert!(!check(0, a));
    assert!(check(0, b));
    assert!(check(
        0,
        ScanoutSpan {
            length: u64::MAX,
            ..a
        }
    ));
    r.gpu.config_write(0x18, 4, 0x8000_0000).unwrap();
    assert!(check(0, b));
    assert!(!check(0, b));
}

#[test]
fn b6_no_tracking_is_conservative() {
    let r = Rig::with(false, false, false, false);
    r.enable();
    let span = ScanoutSpan {
        bar: ScanoutBar::Region,
        offset: 0,
        length: 4,
    };
    for _ in 0..2 {
        assert!(r.mock.host().scanout_written(0, Some(span)));
    }
    assert!(!r.mem.host_mappings().unwrap()[0].2.track_dirty);
    assert!(!r.hv.calls().iter().any(|c| matches!(c, Call::Dirty(..))));
}

#[test]
fn b7_pool_waits_for_pin_and_lease_in_fifo_order() {
    let r = Rig::new();
    r.add();
    let token = r.hv.token(POOL.0);
    assert_eq!(
        r.hv.calls(),
        [
            Call::Map(POOL, token, false),
            Call::Prefault(token, LEN as u64)
        ]
    );
    let pin = r.mem.pin_range(POOL, LEN).unwrap();
    let lease = r.mem.acquire_lease(POOL, 4).unwrap();
    r.mock.host().pool_remove(POOL, LEN as u64);
    let other = Gpa(POOL.0 + (2 << 20));
    r.request(other);
    let deadline = Instant::now() + Duration::from_secs(5);
    while r.mem.pin_range(POOL, 1).is_ok() {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert_eq!(r.hv.calls().last(), Some(&Call::Unmap(token)));
    pin.write_atomic(0, &[9]).unwrap();
    let mut byte = [0];
    lease.read(0, &mut byte).unwrap();
    assert_eq!(byte, [9]);
    drop(lease);
    std::thread::sleep(Duration::from_millis(120));
    assert!(!r.mock.events().contains(&MockEvent::Removed(POOL)));
    assert!(!r.mock.events().contains(&MockEvent::Added(other)));
    drop(pin);
    r.gpu.flush_pool().unwrap();
    assert!(
        r.mock
            .events()
            .ends_with(&[MockEvent::Removed(POOL), MockEvent::Added(other)])
    );
    r.gpu.close().unwrap();
    assert_eq!(r.mock.events().last(), Some(&MockEvent::Removed(other)));
}

#[test]
fn b7_unsupported_prefault_skips_only_the_hint() {
    let r = Rig::new();
    r.hv.no_prefault.store(true, Ordering::Release);
    r.add();
    assert!(r.mock.events().contains(&MockEvent::Added(POOL)));
    assert!(matches!(
        r.hv.calls().as_slice(),
        [Call::Map(POOL, _, false)]
    ));
}

#[test]
fn b7_back_to_back_requests_cannot_overtake_each_other() {
    let r = Rig::new();
    r.request(POOL);
    r.mock.host().pool_remove(POOL, LEN as u64);
    r.gpu.flush_pool().unwrap();
    assert!(
        r.mock
            .events()
            .ends_with(&[MockEvent::Added(POOL), MockEvent::Removed(POOL)])
    );
    assert!(r.mem.host_mappings().unwrap().is_empty());
    assert!(matches!(
        r.hv.calls().as_slice(),
        [Call::Map(..), Call::Prefault(..), Call::Unmap(_)]
    ));
}

#[test]
fn b8_refused_add_rolled_back_and_acknowledged_only_on_remove() {
    let r = Rig::new();
    r.hv.fail_map.store(true, Ordering::SeqCst);
    for gpa in [POOL, Gpa(POOL.0 + 1), Gpa(POOL.0 + (4 << 20))] {
        r.request(gpa);
        assert!(r.gpu.flush_pool().is_err());
        assert!(r.mem.host_mappings().unwrap().is_empty());
        assert!(!r.mock.events().contains(&MockEvent::Added(gpa)));
        assert!(!r.mock.events().contains(&MockEvent::Removed(gpa)));
        r.mock.host().pool_remove(gpa, LEN as u64);
        assert!(r.gpu.flush_pool().is_err());
        assert_eq!(r.mock.events().last(), Some(&MockEvent::Removed(gpa)));
    }
    assert_eq!(r.hv.calls().len(), 1);
    assert!(matches!(
        r.gpu.check_save_ready(),
        Err(VmmError::VmState(_))
    ));
}

#[test]
fn b8_unmap_error_retains_piece_until_successful_retry() {
    let r = Rig::new();
    r.add();
    r.hv.fail_unmap.store(true, Ordering::SeqCst);
    r.mock.host().pool_remove(POOL, LEN as u64);
    assert!(r.gpu.flush_pool().is_err());
    assert!(r.mem.pin_range(POOL, 1).is_ok());
    assert!(!r.mock.events().contains(&MockEvent::Removed(POOL)));
    r.gpu.close().unwrap();
    assert_eq!(r.mock.events().last(), Some(&MockEvent::Removed(POOL)));
}

#[test]
fn b8_close_races_final_lease_drop_without_leaking() {
    for _ in 0..8 {
        let r = Rig::new();
        r.add();
        let weak = Arc::downgrade(&r.mock);
        let lease = r.mem.acquire_lease(POOL, 4).unwrap();
        let gpu = r.gpu.clone();
        let close = std::thread::spawn(move || gpu.close());
        let deadline = Instant::now() + Duration::from_secs(5);
        while r.mem.acquire_lease(POOL, 1).is_ok() {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        drop(lease);
        close.join().unwrap().unwrap();
        assert_eq!(r.mock.events().last(), Some(&MockEvent::Removed(POOL)));
        drop(r);
        assert!(weak.upgrade().is_none());
    }
}

#[test]
fn b8_undrained_close_retains_backend() {
    let r = Rig::new();
    r.add();
    let weak = Arc::downgrade(&r.mock);
    let pin = r.mem.pin_range(POOL, 1).unwrap();
    assert!(r.gpu.close().is_err());
    assert!(!r.mock.events().contains(&MockEvent::Removed(POOL)));
    drop(r);
    pin.write_atomic(0, &[42]).unwrap();
    let mut byte = [0];
    pin.read_atomic(0, &mut byte).unwrap();
    assert_eq!(byte, [42]);
    drop(pin);
    assert!(weak.upgrade().is_some());
}

#[test]
fn b9_quiesce_fences_removal_until_pin_drains() {
    let r = Rig::new();
    r.add();
    let pin = r.mem.pin_range(POOL, 1).unwrap();
    r.mock.host().pool_remove(POOL, LEN as u64);
    let (tx, rx) = std::sync::mpsc::channel();
    let gpu = r.gpu.clone();
    let worker = std::thread::spawn(move || tx.send(gpu.quiesce()).unwrap());
    let deadline = Instant::now() + Duration::from_secs(5);
    while !r.mock.stopped() {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert_eq!(
        rx.recv_timeout(Duration::from_millis(50)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    );
    drop(pin);
    rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
    assert!(r.mock.events().contains(&MockEvent::Removed(POOL)));
    worker.join().unwrap();
    r.gpu.resume().unwrap();
}

#[test]
fn b9_readiness_can_refuse_while_quiesce_succeeds() {
    let r = Rig::new();
    r.mock.refuse_snapshot(true);
    assert!(matches!(
        r.gpu.check_save_ready(),
        Err(VmmError::VmState(_))
    ));
    assert!(!r.mock.stopped());
    r.gpu.quiesce().unwrap();
    assert!(r.mock.stopped());
    r.gpu.resume().unwrap();
}

#[test]
fn b9_quiesce_timeout_cancels_only_the_waiter() {
    let r = Rig::new();
    r.add();
    let pin = r.mem.pin_range(POOL, 1).unwrap();
    r.mock.host().pool_remove(POOL, LEN as u64);
    r.gpu
        .set_pool_flush_timeout(Duration::from_millis(30))
        .unwrap();
    assert!(matches!(r.gpu.quiesce(), Err(VmmError::VmState(_))));
    assert!(!r.mock.stopped());
    assert!(
        r.mock
            .events()
            .ends_with(&[MockEvent::Quiesce, MockEvent::Resume])
    );
    assert!(!r.mock.events().contains(&MockEvent::Removed(POOL)));
    drop(pin);
    r.gpu
        .set_pool_flush_timeout(Duration::from_secs(5))
        .unwrap();
    // Fence again so the worker has processed the abandoned acknowledgement.
    let drained = r.gpu.flush_pool();
    assert!(r.mock.events().contains(&MockEvent::Removed(POOL)));
    assert_eq!(r.gpu.fault(), None);
    drained.unwrap();
    r.gpu.quiesce().unwrap();
    assert!(r.mock.stopped());
    r.gpu.resume().unwrap();
    assert!(!r.mock.stopped());
}

#[test]
fn b9_manager_sparse_roundtrip_refusal_and_truncation() {
    let r = Rig::with(true, false, false, true);
    r.enable();
    let mut mgr = VmStateManager::new(VmStateHeader {
        magic: VMSTATE_MAGIC,
        schema_version: VMSTATE_SCHEMA_V1,
        contract_version: ContractVersion::CURRENT,
        guest_arch: GuestArch::X86_64,
        vcpu_count: 1,
        ram_bytes: 4096,
        arm64_pauth_policy: None,
        disk_bindings: None,
    })
    .unwrap();
    mgr.register(r.gpu.clone()).unwrap();
    let mut stream = Cursor::new(Vec::new());
    r.mock.refuse_snapshot(true);
    assert!(matches!(mgr.save(&mut stream), Err(VmmError::VmState(_))));
    assert!(!r.mock.stopped());
    assert!(!r.mock.events().contains(&MockEvent::Quiesce));
    r.mock.refuse_snapshot(false);
    r.write(MockReimsGpuBackend::OPEN, 1);
    r.write(0x800, 0xfee0_1000);
    r.gpu.config_write(0x42, 2, 0x8000).unwrap();
    r.mock.host().raise_interrupt(0);
    let tail = Gpa(REGION + BAR2_REGION_SIZE - 4);
    r.mem.write_gpa(tail, &[1, 2, 3, 4]).unwrap();
    let sections = mgr.save(&mut stream).unwrap();
    assert!((65536..70000).contains(&sections[0].payload_len));
    assert!(!r.mock.stopped());
    r.mem.write_gpa(tail, &[0; 4]).unwrap();
    r.mem.write_gpa(Gpa(REGION), &[1; 4]).unwrap();
    r.gpu.reset().unwrap();
    // Start restore with BAR4 covering the saved BAR0, and BAR0 in the
    // saved BAR4. Both old handlers must retire before either new one binds.
    r.gpu.config_write(0x10, 4, PAGES as u32).unwrap();
    r.gpu.config_write(0x20, 4, REG as u32).unwrap();
    r.command(6);
    assert!(r.hv.matches(PAGES + 32, 0));
    stream.set_position(0);
    mgr.restore(&mut stream).unwrap();
    assert!(r.hv.matches(REG + 32, 0));
    assert!(!r.hv.matches(PAGES + 32, 0));
    assert_eq!(
        r.bus.mmio_write(Gpa(PAGES), &8u32.to_le_bytes()),
        BusAccessResult::Handled
    );
    assert_eq!(r.mock.events().last(), Some(&MockEvent::Page(0, 8)));
    assert!(!r.mock.stopped());
    assert_eq!(r.read(0x800), 0xfee0_1000);
    assert_eq!(r.read(0xc00), 1);
    assert!(r.mem.pin_range(Gpa(SCAN), 1).is_ok());
    let mut data = [0; 4];
    r.mem.read_gpa(tail, &mut data).unwrap();
    assert_eq!(data, [1, 2, 3, 4]);
    r.mem.read_gpa(Gpa(REGION), &mut data).unwrap();
    assert_eq!(data, [0; 4]);
    stream.get_mut().pop();
    stream.set_position(0);
    assert!(mgr.restore(&mut stream).is_err());
    assert!(!r.mock.stopped());
    r.gpu.quiesce().unwrap();
    assert!(r.gpu.load_from(1, &mut &[0u8; 9][..]).is_err());
    assert!(r.mock.stopped());
}

#[test]
fn b9_sparse_indices_must_increase_strictly() {
    let r = Rig::new();
    r.gpu.quiesce().unwrap();
    for second in [2u32, 1] {
        let mut bytes = vec![0; 15 * 4];
        for index in [2u32, second] {
            bytes.extend_from_slice(&index.to_le_bytes());
            bytes.resize(bytes.len() + 65536, 0xa5);
        }
        bytes.extend_from_slice(&16384u32.to_le_bytes());
        let err = r.gpu.load_from(1, &mut bytes.as_slice()).unwrap_err();
        assert!(
            matches!(err,VmmError::VmState(ref msg) if msg.contains("invalid GPU sparse index"))
        );
    }
    assert!(!r.mock.events().contains(&MockEvent::Load));
}

#[test]
fn b9_bad_sparse_index_or_version_is_rejected() {
    let r = Rig::new();
    r.gpu.quiesce().unwrap();
    let mut header = vec![0; 15 * 4];
    header.extend_from_slice(&16385u32.to_le_bytes());
    assert!(matches!(
        r.gpu.load_from(2, &mut header.as_slice()),
        Err(VmmError::VmState(_))
    ));
    assert!(matches!(
        r.gpu.load_from(1, &mut header.as_slice()),
        Err(VmmError::VmState(_))
    ));
    assert!(!r.mock.events().contains(&MockEvent::Load));
    assert!(r.mock.stopped());
}

#[test]
fn b10_teardown_order_and_late_callbacks() {
    let r = Rig::with(true, false, false, true);
    r.enable();
    r.write(MockReimsGpuBackend::OPEN, 1);
    r.add();
    let tokens = [POOL.0, SCAN, REGION].map(|addr| r.hv.token(addr));
    let old = r.bus.snapshot().unwrap();
    r.gpu.close().unwrap();
    let calls = r.hv.calls();
    assert!(matches!(calls[calls.len() - 4], Call::Off(_)));
    assert!(calls.ends_with(&tokens.map(Call::Unmap)));
    assert!(r.bus.snapshot().unwrap().mmio().is_empty());
    assert!(r.mem.host_mappings().unwrap().is_empty());
    assert_eq!(old.mmio_write(Gpa(REG), &[0; 4]), BusAccessResult::Unmapped);
    let host = r.mock.host();
    host.raise_interrupt(0);
    host.pool_remove(POOL, LEN as u64);
    assert!(!host.route_doorbell(1, DoorbellSite::Register, 2, Some(NotifierHandle::Mock(5))));
    assert_eq!(calls, r.hv.calls());
    assert!(matches!(
        r.gpu.check_save_ready(),
        Err(VmmError::VmState(_))
    ));
}

#[test]
fn refused_pool_map_cannot_release_an_external_pin() {
    use fyrun_memory::{MappingObserver, MappingTransaction, RegionId, RegionLease};
    use std::sync::Mutex;

    struct Reject(Mutex<Option<RegionLease>>);
    impl MappingObserver for Reject {
        fn begin(&self) -> Result<Box<dyn MappingTransaction + '_>, VmmError> {
            Ok(Box::new(self))
        }
    }
    impl MappingTransaction for &Reject {
        fn apply(
            &mut self,
            _: &[RegionId],
            mut added: Vec<(AddressRangeKind, RegionLease)>,
        ) -> Result<(), VmmError> {
            if let Some((_, lease)) = added.pop() {
                *self.0.lock().unwrap() = Some(lease);
                return Err(VmmError::MemoryMap("external map failed after pin".into()));
            }
            Ok(())
        }
        fn commit(self: Box<Self>) {}
    }

    let r = Rig::new();
    let observer = Arc::new(Reject(Mutex::default()));
    r.mem.set_mapping_observer(observer.clone()).unwrap();
    r.request(POOL);
    assert!(r.gpu.flush_pool().is_err());
    assert!(r.mem.acquire_lease(POOL, 1).is_err());
    assert!(observer.0.lock().unwrap().is_some());
    r.mock.host().pool_remove(POOL, LEN as u64);
    r.gpu
        .set_pool_flush_timeout(Duration::from_millis(50))
        .unwrap();
    assert!(r.gpu.flush_pool().is_err());
    assert!(!r.mock.events().contains(&MockEvent::Removed(POOL)));
    drop(observer.0.lock().unwrap().take());
    r.gpu.close().unwrap();
    assert!(r.mock.events().contains(&MockEvent::Removed(POOL)));
}
