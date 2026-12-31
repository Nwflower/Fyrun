use super::harness::*;
use super::support as wireless_support;
use std::sync::atomic::Ordering::SeqCst;
use vmm_contracts::{BusAccessResult::*, Gpa, GuestMemory, MmioHandler, MsiMessage};
use vmm_devices::wireless::{wire::*, *};

#[test]
fn pci_and_mmio_golden() {
    let r = Rig::new();
    assert_eq!(WlanPciConfig::ADDRESS.device, 28);
    for (offset, value) in [
        (0, 0x52481234),
        (8, 0x02800001),
        (0x14, 0),
        (0x18, 0),
        (0x2c, 0x11001af4),
        (0x34, 64),
        (0x3c, 0),
        (64, 17),
        (68, 4096),
        (72, 6144),
    ] {
        assert_eq!(r.d.config_read(offset, 4).unwrap(), value)
    }
    r.d.config_write(16, 4, u32::MAX).unwrap();
    assert_eq!(r.d.config_read(16, 4).unwrap(), 0xffffe000);
    for (o, v) in [
        (0, MAGIC),
        (4, 1),
        (8, 0x05040302),
        (12, 0x0706),
        (0x28, 1),
        (0x54, 0x43),
        (0x58, 0xfefefefe),
        (0x70, 0xfefe),
        (0x74, 0x12121212),
        (0x7c, 0x12121212),
    ] {
        assert_eq!(r.read(o), v)
    }
    assert_eq!(r.d.mmio_read(3, &mut [0; 4]), Fault);
    assert_eq!(r.d.mmio_write(4, &[0; 8]), Fault);
    assert_eq!(r.d.mmio_read(8192, &mut [0; 4]), Unmapped);
    for v in [0, 42, 1] {
        r.write(0x80, v)
    }
    assert_eq!(r.read(0x80), 42);
    r.d.reset().unwrap();
    assert_eq!(r.d.mmio_read(0, &mut [0; 4]), Unmapped);
    r.d.config_write(4, 2, 6).unwrap();
    assert_eq!(r.read(0x80), 0)
}
#[test]
fn rejected_shapes_and_overflow_refuse_before_start() {
    let r = Rig::new();
    for (p, v) in [
        (CFG, 2),
        (CFG + 4, 3),
        (CFG + 8, 65),
        (CFG + 16, 8),
        (CFG + 16, 17),
        (CFG + 16, 8192),
        (CFG + 20, 1517),
        (CFG + 20, 65537),
        (CFG + 52, 123),
        (CFG + 68, 2155),
        (TX, 17),
    ] {
        let old = r.get(p);
        r.word(p, v);
        r.write(28, 1);
        assert_eq!(r.read(16), REFUSED, "{p} {v}");
        r.word(p, old)
    }
    for p in [CFG + 8, TX + 128] {
        r.put(p, &(u64::MAX - 63).to_le_bytes());
        r.write(28, 1);
        assert_eq!(r.read(16), REFUSED);
        r.describe(0);
    }
    r.write(28, 1);
    assert_eq!(r.read(16), RUNNING);
    r.write(20, 0xfff00000);
    r.write(28, 1);
    assert_eq!(r.read(16), REFUSED);
    assert_eq!(r.b.stops.load(SeqCst), 1)
}
#[test]
fn independent_refusal_pending_mask_and_bus_master_stop() {
    let r = Rig::new();
    r.write(28, 1);
    r.write(36, 1);
    r.write(0x48, 1);
    assert_eq!(r.read(0x4c), REFUSED);
    assert_eq!(r.read(16), RUNNING);
    assert!(r.b.link.load(SeqCst));
    assert_eq!(r.read(0x1800), 1);
    r.write(0x1000, 0xfee00000);
    r.write(0x1008, 0x91);
    r.d.config_write(66, 2, 0x8000).unwrap();
    assert!(r.b.irq.lock().unwrap().is_empty());
    r.write(0x100c, 0);
    assert_eq!(
        *r.b.irq.lock().unwrap(),
        [MsiMessage {
            address: 0xfee00000,
            data: 0x91
        }]
    );
    assert_eq!(r.read(0x1800), 0);
    r.describe(DELTA);
    r.write(64, (CFG + DELTA) as u32);
    r.write(72, 1);
    assert_eq!(r.read(76), RUNNING);
    r.word(TX + DELTA, 17);
    r.write(80, 1);
    assert_eq!(r.read(76), REFUSED);
    assert_eq!(r.read(16), RUNNING);
    r.word(TX + DELTA, 0);
    r.write(72, 1);
    r.d.config_write(4, 1, 2).unwrap();
    assert_eq!(r.read(16), STOPPED);
    assert_eq!(r.read(76), STOPPED);
    assert!(!r.b.link.load(SeqCst));
    r.word(TX, 1);
    r.word(TX + DELTA, 1);
    r.write(32, 1);
    r.write(80, 1);
    r.d.config_write(4, 1, 6).unwrap();
    assert_eq!(r.get(TX + 64), 0);
    assert_eq!(r.get(TX + DELTA + 64), 0);
    assert_eq!(r.b.irq.lock().unwrap().len(), 2)
}
#[test]
fn cached_gpas_all_four_rings_and_wake_thresholds() {
    let r = Rig::new();
    r.write(28, 1);
    assert_eq!(r.read(16), RUNNING);
    r.put(TX + 128, &u64::MAX.to_le_bytes());
    r.word(CFG, 0);
    r.word(TX + 136, 14);
    r.put(BUF, &[4; 14]);
    r.word(TX, 1);
    r.word(TX + 4, 1);
    r.b.rx.lock().unwrap().push_back(vec![0xaa; 64]);
    r.b.events
        .lock()
        .unwrap()
        .push_back((4, station::Event::Ready));
    r.word(RX + 68, 1);
    r.word(EVT + 68, 1);
    r.write(32, 1);
    assert_eq!(r.read(16), RUNNING);
    assert_eq!(r.get(TX + 64), 1);
    assert_eq!(r.get(TX + 68), 1);
    assert_eq!(r.get(RX), 1);
    assert_eq!(r.get(RX + 136), 64);
    assert_eq!(r.get(BUF + 0x4000), 0xaaaaaaaa);
    assert_eq!(r.get(EVT), 1);
    assert_eq!(r.get(BUF + 0xc000), 6);
    assert_eq!(r.read(0x1800), 0);
    assert_eq!(*r.b.sent.lock().unwrap(), [vec![4; 14]]);
    r.word(TX + 152, 14);
    r.word(TX, 2);
    r.write(32, 1);
    assert_eq!(r.read(0x1800), 1);
    r.write(28, 0);
    assert_eq!(r.read(0x1800), 0);
    r.write(0x100c, 0);
    r.d.config_write(66, 2, 0x8000).unwrap();
    assert!(r.b.irq.lock().unwrap().is_empty())
}
#[test]
fn awdl_backpressure_leaves_frame_and_request_untouched() {
    let r = Rig::new();
    r.describe(DELTA);
    let req = awdl::Request::Template {
        period: 11,
        records: &[9, 8],
    }
    .encode(10)
    .unwrap();
    r.put(BUF + DELTA + 0x8000, &req);
    r.word(REQ + DELTA + 136, req.len() as u32);
    r.word(REQ + DELTA, 1);
    r.put(BUF + DELTA, &[7; 14]);
    r.word(TX + DELTA + 136, 14);
    r.word(TX + DELTA, 1);
    r.b.blocked.store(true, SeqCst);
    r.write(64, (CFG + DELTA) as u32);
    r.write(72, 1);
    assert_eq!(r.read(76), 1);
    for ring in [REQ, TX] {
        assert_eq!(r.get(ring + DELTA + 64), 0)
    }
    r.b.blocked.store(false, SeqCst);
    r.d.wake(Side::Awdl).unwrap();
    assert_eq!(r.read(76), 1);
    for ring in [REQ, TX] {
        assert_eq!(r.get(ring + DELTA + 64), 1)
    }
    assert_eq!(*r.b.sent.lock().unwrap(), [vec![7; 14]])
}
#[test]
fn join_key_is_zero_before_consumer_or_refusal() {
    for fail in [false, true] {
        let r = Rig::new();
        r.b.fail.store(fail, SeqCst);
        let req = station::Request::Join {
            ssid: b"abc",
            bssid: [0; 6],
            security: 1,
            key_kind: 1,
            key: &[0xc3; 32],
        }
        .encode(9)
        .unwrap();
        r.put(BUF + 0x8000, &req);
        r.word(REQ + 136, 124);
        r.word(REQ, 1);
        r.write(28, 1);
        assert_eq!(r.read(16), if fail { REFUSED } else { RUNNING });
        assert_eq!(r.b.joins.load(SeqCst), 1);
        let mut keys = [1; 64];
        r.m.read_gpa(Gpa(BUF + 0x8000 + 60), &mut keys).unwrap();
        assert_eq!(keys, [0; 64]);
        assert_eq!(r.get(REQ + 64), u32::from(!fail));
    }
}
#[test]
fn budget_reschedules_and_drop_drains() {
    let r = Rig::new();
    r.word(CFG + 16, 512);
    for j in 0..300 {
        r.put(TX + 128 + j * 16, &BUF.to_le_bytes());
        r.word(TX + 136 + j * 16, 14)
    }
    r.word(TX, 300);
    r.write(28, 1);
    for _ in 0..3 {
        assert_eq!(r.read(16), RUNNING)
    }
    assert_eq!(r.get(TX + 64), 300);
    assert_eq!(r.b.sent.lock().unwrap().len(), 300);
    drop(r.d);
    assert_eq!(r.b.stops.load(SeqCst), 1)
}
#[test]
fn dma_failure_on_payload_refuses_and_reports_error() {
    let r = Rig::new();
    r.put(TX + 128, &0x200000u64.to_le_bytes());
    r.word(TX + 136, 14);
    r.word(TX, 1);
    r.write(28, 1);
    assert_eq!(r.read(16), REFUSED);
    assert_eq!(r.read(0x1800), 1);
    assert!(r.d.take_error().unwrap().is_some());
    assert_eq!(r.get(TX + 64), 0)
}
#[test]
fn wrapping_wake_excludes_now_includes_before() {
    for before in [0, u32::MAX - 1, u32::MAX] {
        for moved in 0..=16 {
            let now = before.wrapping_add(moved);
            for k in 0..=17 {
                assert_eq!(rwl_passed(before.wrapping_add(k), now, before), k < moved)
            }
            assert!(!rwl_passed(before.wrapping_sub(1), now, before))
        }
    }
}

struct Traced {
    ram: std::sync::Arc<vmm_core::memory::GuestMemoryManager>,
    calls: std::sync::atomic::AtomicUsize,
    gate: std::sync::Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
}
type Res<T> = Result<T, vmm_contracts::VmmError>;
impl GuestMemory for Traced {
    fn ram_size(&self) -> u64 {
        self.ram.ram_size()
    }
    fn read_gpa(&self, p: Gpa, b: &mut [u8]) -> Res<()> {
        self.calls.fetch_add(1, SeqCst);
        if p.0 == BUF
            && let Some((ready, release)) = self.gate.lock().unwrap().take()
        {
            ready.send(()).unwrap();
            release
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
        }
        self.ram.read_gpa(p, b)
    }
    fn write_gpa(&self, p: Gpa, b: &[u8]) -> Res<()> {
        self.calls.fetch_add(1, SeqCst);
        self.ram.write_gpa(p, b)
    }
    fn pin_range(&self, p: Gpa, n: usize) -> Res<vmm_contracts::PinnedGuestSlice> {
        self.calls.fetch_add(1, SeqCst);
        self.ram.pin_range(p, n)
    }
    fn load_u16_atomic(&self, p: Gpa) -> Res<u16> {
        self.calls.fetch_add(1, SeqCst);
        self.ram.load_u16_atomic(p)
    }
    fn store_u16_atomic(&self, p: Gpa, v: u16) -> Res<()> {
        self.calls.fetch_add(1, SeqCst);
        self.ram.store_u16_atomic(p, v)
    }
}
#[test]
fn stop_and_reset_drain_inflight_dma_then_ignore_late_wakes() {
    use std::{
        sync::{Arc, mpsc},
        time::Duration,
    };
    for reset in [false, true] {
        let r = Rig::new();
        let (ready, waiting) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let m = Arc::new(Traced {
            ram: r.m.clone(),
            calls: Default::default(),
            gate: std::sync::Mutex::new(Some((ready, resume))),
        });
        let d = Arc::new(ReimsWlan::new(m.clone(), r.b.clone(), r.b.clone(), [2; 6]).unwrap());
        d.config_write(4, 2, 6).unwrap();
        r.word(TX, 1);
        r.word(TX + 136, 14);
        assert_eq!(d.mmio_write(20, &(CFG as u32).to_le_bytes()), Handled);
        assert_eq!(d.mmio_write(28, &1u32.to_le_bytes()), Handled);
        waiting.recv_timeout(Duration::from_secs(5)).unwrap();
        let stop = d.clone();
        let (tx, rx) = mpsc::channel();
        let join = std::thread::spawn(move || {
            if reset {
                stop.reset().unwrap()
            } else {
                assert_eq!(stop.mmio_write(28, &[0; 4]), Handled)
            }
            tx.send(()).unwrap()
        });
        assert!(rx.recv_timeout(Duration::from_millis(10)).is_err());
        release.send(()).unwrap();
        join.join().unwrap();
        let n = m.calls.load(SeqCst);
        assert_eq!(n, 6);
        r.word(TX, 2);
        r.word(TX + 152, 14);
        d.config_write(4, 2, 6).unwrap();
        d.config_write(66, 2, 0x8000).unwrap();
        assert_eq!(d.mmio_write(0x100c, &[0; 4]), Handled);
        d.wake(Side::Wifi).unwrap();
        assert_eq!(d.mmio_write(32, &1u32.to_le_bytes()), Handled);
        drop(d);
        assert_eq!(n, m.calls.load(SeqCst));
        assert_eq!(r.get(TX + 64), 1);
        assert!(r.b.irq.lock().unwrap().is_empty());
    }
}
#[test]
fn full_rx_arms_space_and_rechecks_on_doorbell() {
    let r = Rig::new();
    r.b.rx.lock().unwrap().extend((0..17).map(|i| vec![i; 14]));
    r.write(28, 1);
    assert_eq!(r.read(16), RUNNING);
    assert_eq!(r.get(RX), 16);
    assert_eq!(r.get(RX + 4), 0);
    assert_eq!(r.b.rx.lock().unwrap().len(), 1);
    r.word(RX + 64, 1);
    r.write(32, 2);
    assert_eq!(r.read(16), RUNNING);
    assert_eq!(r.get(RX), 17);
    assert_eq!(r.get(RX + 4), 1);
    assert_eq!(r.get(BUF + 0x4000), 0x10101010);
}

#[test]
fn final_handle_released_from_worker_suppresses_remaining_dma_and_irq() {
    use std::{
        sync::{Arc, mpsc},
        time::{Duration, Instant},
    };
    let r = Rig::new();
    let b = Arc::new(wireless_support::Radio::default());
    let d = Arc::new(ReimsWlan::new(r.m.clone(), b.clone(), b.clone(), [2; 6]).unwrap());
    d.config_write(4, 2, 6).unwrap();
    d.config_write(66, 2, 0x8000).unwrap();
    assert_eq!(d.mmio_write(0x100c, &[0; 4]), Handled);
    assert_eq!(d.mmio_write(20, &(CFG as u32).to_le_bytes()), Handled);
    let (release, wait) = mpsc::channel();
    let last = d.clone();
    b.rx.lock().unwrap().push_back(vec![0x77; 14]);
    *b.on_receive.lock().unwrap() = Some(Box::new(move || {
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
        drop(last);
    }));
    assert_eq!(d.mmio_write(28, &1u32.to_le_bytes()), Handled);
    drop(d);
    release.send(()).unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    while Arc::strong_count(&b) != 1 && Instant::now() < until {
        std::thread::yield_now()
    }
    assert_eq!(Arc::strong_count(&b), 1);
    assert_eq!(b.stops.load(SeqCst), 1);
    assert_eq!(r.get(RX), 0);
    assert_eq!(r.get(BUF + 0x4000), 0);
    assert!(b.irq.lock().unwrap().is_empty());
}
