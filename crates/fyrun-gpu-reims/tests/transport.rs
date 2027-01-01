mod common;
mod transport {
    mod display_timeline;
    mod hardening;
    mod lifecycle;
}
use common::*;
use fyrun_gpu_reims::*;
use fyrun_types::{BusAccessResult, MmioHandler};
use fyrun_types::{BusAccessResult::*, Gpa, GuestMemory, MsiMessage, NotifierHandle};
use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

#[test]
fn b1_pci_probe_move_disable_and_bounds() {
    let r = Rig::with(true, false, false, true);
    for (off, val) in [
        (0, 0x5247_1234),
        (4, 0x10_0000),
        (8, 0x0380_0000),
        (0x34, 0x40),
        (0x3c, 0),
        (0x40, 0x5011),
        (0x44, 0x800),
        (0x48, 0xc00),
    ] {
        assert_eq!(r.gpu.config_read(off, 4).unwrap(), val);
    }
    assert_eq!(r.gpu.config_read(2, 2).unwrap(), 0x5247);
    assert!(r.gpu.config_write(3, 2, 0).is_err());
    r.command(2);
    for (reg, value) in [
        (0x10, 0xffff_f000),
        (0x14, 0),
        (0x18, 0xc000_000c),
        (0x1c, u32::MAX),
        (0x20, 0xffc0_0000),
        (0x24, 0xf000_0008),
    ] {
        r.gpu.config_write(reg, 4, u32::MAX).unwrap();
        assert_eq!(r.gpu.config_read(reg, 4).unwrap(), value);
    }
    assert!(r.hv.calls().is_empty());
    assert!(r.mem.host_mappings().unwrap().is_empty());
    r.command(0);
    r.program();
    assert!(r.hv.calls().is_empty());
    r.command(6);
    assert_eq!(r.gpu.config_read(0x18, 4).unwrap(), REGION as u32 | 12);
    assert_eq!(
        r.mem.host_mappings().unwrap()[0].2.byte_len,
        BAR2_REGION_SIZE
    );
    let before = r.hv.calls();
    r.gpu.config_write(0x18, 4, u32::MAX).unwrap();
    assert!(r.gpu.config_write(0x1c, 4, 1).is_err());
    assert!(r.gpu.config_write(0x10, 4, 0xe000_0000).is_err());
    assert!(r.gpu.config_write(0x10, 4, REGION as u32).is_err());
    assert_eq!(r.hv.calls(), before);
    r.gpu.config_write(0x18, 4, 0x8000_0000).unwrap();
    assert!(r.mem.pin_range(Gpa(REGION), 1).is_err());
    assert!(r.mem.pin_range(Gpa(0x8000_0000), 1).is_ok());
    r.command(0);
    assert!(r.hv.maps.lock().unwrap().is_empty());
    assert!(r.mem.host_mappings().unwrap().is_empty());
    assert_eq!(r.bus.mmio_read(Gpa(REG), &mut [0; 4]), Unmapped);
}

#[test]
fn b1_external_mmio_rejects_memory_and_register_bars() {
    struct External;
    impl MmioHandler for External {
        fn mmio_read(&self, _: u64, data: &mut [u8]) -> BusAccessResult {
            data.fill(0xab);
            Handled
        }
        fn mmio_write(&self, _: u64, _: &[u8]) -> BusAccessResult {
            Fault
        }
    }
    let r = Rig::new();
    let external = 0x8000_1000;
    let id = r
        .bus
        .register_mmio(Gpa(external), 4096, Arc::new(External))
        .unwrap();
    r.enable();
    assert!(r.gpu.config_write(0x18, 4, 0x8000_0000).is_err());
    assert!(r.mem.pin_range(Gpa(REGION), 1).is_ok());
    assert!(r.mem.pin_range(Gpa(external), 1).is_err());
    assert!(r.gpu.config_write(0x10, 4, external as u32).is_err());
    assert!(r.hv.matches(REG + 32, 0));
    let mut data = [0; 4];
    assert_eq!(r.bus.mmio_read(Gpa(external), &mut data), Handled);
    assert_eq!(data, [0xab; 4]);
    r.bus.unregister_mmio(id).unwrap();
}

#[test]
fn b1_failed_enable_and_failed_move_roll_back() {
    let r = Rig::new();
    r.program();
    r.hv.fail_map.store(true, Ordering::SeqCst);
    assert!(r.gpu.config_write(4, 2, 6).is_err());
    assert!(r.mem.host_mappings().unwrap().is_empty());
    assert!(r.bus.snapshot().unwrap().mmio().is_empty());
    assert!(r.hv.bells.lock().unwrap().is_empty());
    r.command(6);
    for fail in [&r.hv.fail_map, &r.hv.fail_unmap] {
        fail.store(true, Ordering::SeqCst);
        assert!(r.gpu.config_write(0x18, 4, 0x8000_0000).is_err());
        assert_eq!(r.gpu.config_read(0x18, 4).unwrap(), REGION as u32 | 12);
        assert!(r.mem.pin_range(Gpa(REGION), 1).is_ok());
        assert!(r.mem.pin_range(Gpa(0x8000_0000), 1).is_err());
    }
}

#[test]
fn b2_width_routing_table_and_pba() {
    let r = Rig::new();
    r.enable();
    assert_eq!(r.gpu.config_read(0x24, 4).unwrap(), 0);
    r.write(0x30, 42);
    assert_eq!(r.read(0x30), 42);
    for g in [REG, PAGES] {
        for (delta, width) in [(0, 1), (0, 2), (0, 8), (2, 4)] {
            assert_eq!(r.bus.mmio_write(Gpa(g + delta), &vec![0; width]), Fault);
            assert_eq!(r.bus.mmio_read(Gpa(g + delta), &mut vec![0; width]), Fault);
        }
    }
    assert_eq!(
        r.bus.mmio_write(Gpa(PAGES + 16384), &7u32.to_le_bytes()),
        Handled
    );
    let mut buf = [9; 4];
    assert_eq!(r.bus.mmio_read(Gpa(PAGES), &mut buf), Handled);
    assert_eq!(buf, [0; 4]);
    assert!(r.mock.events().contains(&MockEvent::Page(16384, 7)));
    let events = r.mock.events();
    for off in [0x800, 0x808, 0x810, 0xc00, 0xff8] {
        assert_eq!(r.bus.mmio_write(Gpa(REG + off), &[1; 8]), Handled);
        let mut bytes = [2; 8];
        assert_eq!(r.bus.mmio_read(Gpa(REG + off), &mut bytes), Handled);
        if off >= 0x810 {
            assert_eq!(bytes, [0; 8]);
        }
    }
    assert_eq!(r.bus.mmio_read(Gpa(REG + 0x801), &mut [0; 4]), Fault);
    assert_eq!(r.mock.events(), events);
}

#[test]
fn b3_synchronous_irq_masks_pba_and_bus_master() {
    let r = Rig::new();
    r.enable();
    let msg = MsiMessage {
        address: 0x1_fee0_1000,
        data: 0x4091,
    };
    assert_eq!(
        r.bus
            .mmio_write(Gpa(REG + 0x800), &msg.address.to_le_bytes()),
        Handled
    );
    r.write(0x808, msg.data);
    let raise = || r.write(MockReimsGpuBackend::INTERRUPT, 1);
    raise();
    assert_eq!(r.read(0xc00), 0);
    r.gpu.config_write(0x43, 1, 0x80).unwrap();
    raise();
    raise();
    r.write(0xc00, 0);
    assert_eq!(r.read(0xc00), 1);
    assert!(r.hv.messages().is_empty());
    r.write(0x80c, 0);
    r.write(0x80c, 0);
    assert_eq!(r.hv.messages(), [msg]);
    assert_eq!(r.read(0xc00), 0);
    r.command(2);
    raise();
    raise();
    r.command(6);
    r.command(6);
    assert_eq!(r.hv.messages(), [msg; 2]);
    r.gpu.config_write(0x42, 2, 0xc000).unwrap();
    raise();
    r.gpu.config_write(0x42, 2, 0x8000).unwrap();
    raise();
    r.mock.host().raise_interrupt(1);
    assert_eq!(r.hv.messages(), [msg; 4]);
}

#[test]
fn b4_routes_replace_move_disable_and_rebind() {
    let r = Rig::new();
    r.enable();
    let host = r.mock.host();
    let reg = DoorbellSite::Register;
    let page = DoorbellSite::Page(255);
    let h = Some(NotifierHandle::Mock(42));
    assert!(host.route_doorbell(10, reg, 2, h));
    assert!(host.route_doorbell(11, page, 4, h));
    assert!(host.route_doorbell(12, reg, 2, h));
    host.route_doorbell(10, reg, 2, None);
    assert!(r.hv.matches(REG + 32, 0) && r.hv.matches(REG + 32, 2));
    assert!(r.hv.matches(PAGES + 255 * 16384, 4));
    let stale = r.bus.snapshot().unwrap();
    let count = r.hv.calls().len();
    r.gpu.config_write(0x10, 4, 0xd000_1000).unwrap();
    assert_eq!(stale.mmio_write(Gpa(REG + 32), &[0; 4]), Unmapped);
    assert!(matches!(
        &r.hv.calls()[count..],
        [Call::Off(_), Call::Off(_), Call::Bell(..), Call::Bell(..)]
    ));
    assert!(!r.hv.matches(REG + 32, 2));
    assert!(r.hv.matches(REG + 4096 + 32, 2));
    assert!(r.hv.matches(REG + 4096 + 32, 0));
    r.gpu.config_write(0x20, 4, 0xd080_0000).unwrap();
    assert!(r.hv.matches(0xd080_0000 + 255 * 16384, 4));
    r.command(0);
    assert!(r.hv.bells.lock().unwrap().is_empty());
    r.command(6);
    assert!(r.hv.matches(REG + 4096 + 32, 2));
    host.route_doorbell(12, reg, 2, None);
    assert!(!r.hv.matches(REG + 4096 + 32, 2));
    assert_eq!(
        r.mock.events(),
        [MockEvent::Control(NotifierHandle::Mock(1))]
    );
}

#[test]
fn b4_p001_gating_and_refusal_preserve_inline_rings() {
    for opt in [false, true] {
        let r = Rig::with(false, true, opt, true);
        r.hv.refuse.store(true, Ordering::SeqCst);
        r.enable();
        assert_eq!(
            r.hv.calls()
                .iter()
                .filter(|c| matches!(c, Call::Bell(..)))
                .count(),
            usize::from(opt)
        );
        assert!(!r.mock.host().route_doorbell(
            1,
            DoorbellSite::Page(1),
            6,
            Some(NotifierHandle::Mock(2))
        ));
        for _ in 0..3 {
            r.write(32, 0);
            assert_eq!(
                r.bus.mmio_write(Gpa(PAGES + 16384), &6u32.to_le_bytes()),
                Handled
            );
        }
        for event in [MockEvent::Write(32, 0), MockEvent::Page(16384, 6)] {
            assert_eq!(r.mock.events().iter().filter(|&&e| e == event).count(), 3);
        }
        assert!(r.gpu.fault().is_none());
    }
}

#[test]
fn b4_unique_key_collision_keeps_the_original_route() {
    let r = Rig::with(false, true, true, true);
    r.enable();
    assert!(r.hv.matches(REG + 32, 0));
    let host = r.mock.host();
    let handle = Some(NotifierHandle::Mock(12));
    assert!(host.route_doorbell(5, DoorbellSite::Register, 8, handle));
    assert!(!host.route_doorbell(6, DoorbellSite::Page(2), 8, handle));
    assert!(r.hv.matches(REG + 32, 8));
    assert_eq!(
        r.bus.mmio_write(Gpa(PAGES + 32768), &8u32.to_le_bytes()),
        Handled
    );
    assert_eq!(r.mock.events().last(), Some(&MockEvent::Page(32768, 8)));
}

#[test]
fn b5_opposite_writes_wait_for_inflight_map_and_unmap() {
    let r = Rig::with(true, false, false, true);
    r.enable();
    let timeout = Duration::from_secs(3);
    for initial in [false, true] {
        r.write(MockReimsGpuBackend::OPEN, u32::from(initial));
        let addr = Gpa(REG + MockReimsGpuBackend::OPEN);
        let before = r.hv.calls().len();
        // FakeHv logs map/unmap before updating its table. Hold that table to
        // pause reconciliation after sampling open but before publishing mapped.
        let maps = r.hv.maps.lock().unwrap();
        let bus = r.bus.clone();
        let first =
            std::thread::spawn(move || bus.mmio_write(addr, &u32::from(!initial).to_le_bytes()));
        let deadline = Instant::now() + timeout;
        while r.hv.calls().len() == before {
            assert!(
                Instant::now() < deadline,
                "first write did not reach the HV"
            );
            std::thread::yield_now();
        }
        assert_eq!(r.mock.scanouts_open(), !initial);
        let (done, completion) = mpsc::channel();
        let bus = r.bus.clone();
        let second = std::thread::spawn(move || {
            let result = bus.mmio_write(addr, &u32::from(initial).to_le_bytes());
            done.send(result).unwrap();
        });
        // The second writer now sees open == old mapped. Only bar5_changing
        // prevents it from returning before the first writer commits.
        while r.mock.scanouts_open() != initial {
            assert!(
                Instant::now() < deadline,
                "second write did not reach the backend"
            );
            std::thread::yield_now();
        }
        let early = completion.recv_timeout(Duration::from_millis(30));
        drop(maps);
        assert_eq!(first.join().unwrap(), Handled);
        second.join().unwrap();
        assert_eq!(early, Err(mpsc::RecvTimeoutError::Timeout));
        assert_eq!(completion.recv_timeout(timeout).unwrap(), Handled);
        let open = r.mock.scanouts_open();
        assert_eq!(open, initial);
        let mapped = r.hv.maps.lock().unwrap().values().any(|&g| g == Gpa(SCAN));
        assert_eq!(mapped, open);
        assert_eq!(r.mem.pin_range(Gpa(SCAN), 1).is_ok(), open);
    }
}

#[test]
fn b5_stable_scanout_doorbells_do_not_wait_for_dirty_query() {
    let r = Rig::with(true, false, false, true);
    r.enable();
    r.write(MockReimsGpuBackend::OPEN, 1);
    let (start, started) = mpsc::channel();
    let (finish, finished) = mpsc::channel();
    let timeout = Duration::from_secs(3);
    *r.hv.on_query.lock().unwrap() = Some(Box::new(move || {
        // The watch holds the BAR lock while taking the bitmap.
        start.send(()).unwrap();
        finished.recv_timeout(timeout).unwrap();
    }));
    let host = r.mock.host().clone();
    let query = std::thread::spawn(move || {
        host.scanout_written(
            1,
            Some(ScanoutSpan {
                bar: ScanoutBar::Scanouts,
                offset: 0,
                length: 4096,
            }),
        )
    });
    started.recv_timeout(timeout).unwrap();
    r.write(32, 0);
    finish.send(()).unwrap();
    assert!(query.join().unwrap());
    assert_eq!(r.mock.events().last(), Some(&MockEvent::Write(32, 0)));
}

#[test]
fn b5_scanouts_follow_backend_decode_and_reset() {
    let r = Rig::with(true, false, false, true);
    r.enable();
    let open = || r.mem.pin_range(Gpa(SCAN), 1).is_ok();
    assert!(!open());
    r.write(MockReimsGpuBackend::OPEN, 1);
    assert!(open());
    let t = r.hv.token(SCAN);
    assert!(r.hv.calls().contains(&Call::Map(Gpa(SCAN), t, true)));
    let span = ScanoutSpan {
        bar: ScanoutBar::Scanouts,
        offset: 4095,
        length: 2,
    };
    assert!(r.mock.host().scanout_written(1, Some(span)));
    assert!(!r.mock.host().scanout_written(1, Some(span)));
    assert_eq!(r.hv.calls().last(), Some(&Call::Dirty(t, 0, 8192)));
    r.command(0);
    assert!(!open());
    r.command(6);
    assert!(open());
    assert!(r.mock.host().scanout_written(1, Some(span)));
    r.write(MockReimsGpuBackend::OPEN, 0);
    assert!(!open());
    r.write(MockReimsGpuBackend::OPEN, 1);
    r.gpu.reset().unwrap();
    assert!(!open());
    assert!(!r.mock.scanouts_open());
}

#[test]
fn observed_bar_move_publishes_one_complete_snapshot() {
    use fyrun_memory::{
        GuestMemoryManager, MappingObserver, MappingTransaction, RegionId, RegionLease,
    };
    use fyrun_types::{AddressRangeKind, VmmError};
    use std::sync::{Mutex, Weak};

    type Event = (usize, Vec<Gpa>, Vec<Gpa>);
    struct Observer(Weak<GuestMemoryManager>, Mutex<Vec<Event>>);
    impl Observer {
        fn visible(&self) -> Vec<Gpa> {
            self.0
                .upgrade()
                .unwrap()
                .host_mappings()
                .unwrap()
                .iter()
                .map(|m| m.1)
                .collect()
        }
    }
    impl MappingObserver for Observer {
        fn begin(&self) -> Result<Box<dyn MappingTransaction + '_>, VmmError> {
            Ok(Box::new(self))
        }
    }
    impl MappingTransaction for &Observer {
        fn apply(
            &mut self,
            removed: &[RegionId],
            added: Vec<(AddressRangeKind, RegionLease)>,
        ) -> Result<(), VmmError> {
            let mut events = self.1.lock().unwrap();
            events.push((
                removed.len(),
                added.iter().map(|(_, l)| l.gpa()).collect(),
                self.visible(),
            ));
            Ok(())
        }
        fn commit(self: Box<Self>) {
            let mut events = self.1.lock().unwrap();
            events.push((0, vec![], self.visible()));
        }
    }
    let r = Rig::new();
    r.enable();
    let old = Gpa(REGION);
    let new = Gpa(0x8000_0000);
    let pinned = r.mem.acquire_lease(old, 1).unwrap();
    let observer = Arc::new(Observer(Arc::downgrade(&r.mem), Mutex::default()));
    r.mem.set_mapping_observer(observer.clone()).unwrap();
    observer.1.lock().unwrap().clear();
    r.gpu.config_write(0x18, 4, new.0 as u32).unwrap();
    assert_eq!(
        *observer.1.lock().unwrap(),
        [(1, vec![new], vec![old]), (0, vec![], vec![new])]
    );
    assert_eq!(
        pinned.host_va(),
        r.mem.acquire_lease(new, 1).unwrap().host_va()
    );
    assert!(r.mem.acquire_lease(old, 1).is_err());
}
