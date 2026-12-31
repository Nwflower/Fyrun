mod recovery;
use crate::common::*;
use std::sync::{Arc, Barrier, atomic::Ordering, mpsc};
use std::thread;
use std::time::Duration;
use vmm_contracts::{BusAccessResult::*, Gpa, GuestMemory, NotifierHandle, VmStateCodec, VmmError};
use vmm_reims_gpu::*;

const WAIT: Duration = Duration::from_secs(5);
const SPAN: ScanoutSpan = ScanoutSpan {
    bar: ScanoutBar::Scanouts,
    offset: 4095,
    length: 2,
};

fn request(r: &Rig, gpa: Gpa, len: usize) {
    // SAFETY: Rig pins this exact backend. Every request owns distinct storage
    // until its acknowledgement or destruction, including malformed duplicates.
    unsafe { r.mock.request_pool(gpa, len).unwrap() }
}

fn route(r: &Rig) -> bool {
    r.mock
        .host()
        .route_doorbell(7, DoorbellSite::Page(0), 8, Some(NotifierHandle::Mock(9)))
}

#[test]
fn same_gpa_new_backing_and_shorter_extent() {
    let r = Rig::new();
    request(&r, POOL, 2 * LEN);
    r.gpu.flush_pool().unwrap();
    let first = r.hv.token(POOL.0);
    r.mem.write_gpa(POOL, &[42]).unwrap();
    r.mock.host().pool_remove(POOL, (2 * LEN) as u64);
    r.gpu.flush_pool().unwrap();
    r.add();
    assert_ne!(first, r.hv.token(POOL.0));
    let mut byte = [1];
    r.mem.read_gpa(POOL, &mut byte).unwrap();
    assert_eq!(byte, [0]);
    assert!(r.mem.pin_range(Gpa(POOL.0 + LEN as u64), 1).is_err());
    r.gpu.close().unwrap();
    assert!(r.mem.host_mappings().unwrap().is_empty());
    assert!(r.hv.maps.lock().unwrap().is_empty());
    assert_eq!(
        r.mock
            .events()
            .iter()
            .filter(|e| **e == MockEvent::Removed(POOL))
            .count(),
        2
    );
}

#[test]
fn duplicate_overlap_alignment_overflow_and_wrong_remove_leave_original_intact() {
    let r = Rig::new();
    request(&r, POOL, 3 << 20);
    r.gpu.flush_pool().unwrap();
    let token = r.hv.token(POOL.0);
    r.mem.write_gpa(POOL, &[42]).unwrap();
    for (gpa, len) in [
        (POOL, LEN),
        (Gpa(POOL.0 + (2 << 20)), LEN),
        (Gpa(POOL.0 + 4096), LEN),
        (Gpa(POOL.0 + (4 << 20)), LEN - 1),
        (Gpa(u64::MAX - (2 << 20) + 1), 2 << 20),
    ] {
        request(&r, gpa, len);
        assert!(r.gpu.flush_pool().is_err());
        assert_eq!(r.hv.token(POOL.0), token);
        assert_eq!(r.mem.host_mappings().unwrap().len(), 1);
    }
    r.mock.host().pool_remove(POOL, LEN as u64);
    assert!(r.gpu.flush_pool().is_err());
    let mut byte = [0];
    r.mem.read_gpa(POOL, &mut byte).unwrap();
    assert_eq!(byte, [42]);
    assert_eq!(r.hv.calls().len(), 2);
    r.gpu.close().unwrap();
    assert!(r.hv.maps.lock().unwrap().is_empty());
}

#[test]
fn recycled_scanout_dirty_each_frame_cancel_and_missed_resize() {
    let r = Rig::with(true, false, false, true);
    r.enable();
    r.write(MockReimsGpuBackend::OPEN, 1);
    let poll = || r.mock.host().scanout_written(1, Some(SPAN));
    assert!(poll());
    let token = r.hv.token(SCAN);
    for frame in 0..16 {
        r.hv.pages.lock().unwrap().insert((token, frame % 2));
        assert!(poll());
        assert!(!poll());
    }
    // The nested resize misses the BAR lock. A return to the identical old
    // span is still a new watch, even without any newly dirtied pages.
    *r.hv.nested.lock().unwrap() = Some(ScanoutSpan {
        length: 8192,
        ..SPAN
    });
    assert!(!poll());
    assert!(poll());
    assert!(!poll());
    let host = r.mock.host().clone();
    *r.hv.on_query.lock().unwrap() = Some(Box::new(move || {
        assert!(!host.scanout_written(1, None));
    }));
    assert!(!poll());
    assert!(poll());
    assert!(!poll());
    r.write(MockReimsGpuBackend::OPEN, 0);
    assert!(r.mem.pin_range(Gpa(SCAN), 1).is_err());
    r.write(MockReimsGpuBackend::OPEN, 1);
    assert_ne!(token, r.hv.token(SCAN));
    assert!(poll());
}

#[test]
fn asynchronous_msi_is_drained_before_disable_reset_and_close_return() {
    for action in 0..3 {
        let r = Rig::new();
        r.enable();
        r.gpu.config_write(0x42, 2, 0x8000).unwrap();
        r.write(0x80c, 0);
        let (entered, start) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        *r.hv.on_msi.lock().unwrap() = Some(Box::new(move || {
            entered.send(()).unwrap();
            wait.recv_timeout(WAIT).unwrap();
        }));
        let host = r.mock.host().clone();
        let irq = thread::spawn(move || host.raise_interrupt(0));
        start.recv_timeout(WAIT).unwrap();
        let (done, completion) = mpsc::channel();
        let gpu = r.gpu.clone();
        let change = thread::spawn(move || {
            let result = match action {
                0 => gpu.config_write(4, 2, 2),
                1 => gpu.reset(),
                _ => gpu.close(),
            };
            done.send(result).unwrap();
        });
        let early = completion.recv_timeout(Duration::from_millis(40));
        release.send(()).unwrap();
        irq.join().unwrap();
        change.join().unwrap();
        assert_eq!(early, Err(mpsc::RecvTimeoutError::Timeout));
        completion.recv_timeout(WAIT).unwrap().unwrap();
        r.mock.host().raise_interrupt(0);
        assert_eq!(r.hv.messages().len(), 1);
    }
}

#[test]
fn reset_remap_hotplug_and_close_under_doorbell_storm() {
    let r = Arc::new(Rig::with(true, false, false, true));
    r.enable();
    let old = r.bus.snapshot().unwrap();
    let weak = Arc::downgrade(&r.mock);
    let barrier = Arc::new(Barrier::new(3));
    let (done, completion) = mpsc::channel();
    let mut workers = Vec::new();
    for id in 0..2 {
        let r = r.clone();
        let barrier = barrier.clone();
        let done = done.clone();
        workers.push(thread::spawn(move || {
            let mut handled = 0;
            for i in 0..2000u32 {
                if id == 0 {
                    let result = r.bus.mmio_write(Gpa(PAGES), &8u32.to_le_bytes());
                    handled += usize::from(result == Handled);
                    route(&r);
                    r.mock.host().raise_interrupt(0);
                } else {
                    let result = r
                        .bus
                        .mmio_write(Gpa(REG + MockReimsGpuBackend::OPEN), &(i & 1).to_le_bytes());
                    handled += usize::from(result == Handled);
                    r.mock
                        .host()
                        .scanout_written(1, (i % 3 != 0).then_some(SPAN));
                }
                if i == 0 {
                    barrier.wait();
                }
            }
            done.send((id, handled)).unwrap();
        }));
    }
    barrier.wait();
    for _ in 0..16 {
        r.command(2);
        r.gpu.config_write(0x20, 4, 0xd080_0000).unwrap();
        r.gpu.quiesce().unwrap();
        r.gpu.resume().unwrap();
        r.gpu.reset().unwrap();
        r.enable();
    }
    r.gpu.close().unwrap();
    for worker in workers {
        let (id, handled) = completion.recv_timeout(WAIT).unwrap();
        worker.join().unwrap();
        assert!(handled > 0);
        let events = r.mock.events();
        assert_eq!(
            events
                .iter()
                .filter(|e| match e {
                    MockEvent::Page(0, 8) => id == 0,
                    MockEvent::Write(MockReimsGpuBackend::OPEN, _) => id == 1,
                    _ => false,
                })
                .count(),
            handled
        );
    }
    assert_eq!(old.mmio_write(Gpa(PAGES), &[0; 4]), Unmapped);
    assert!(r.hv.bells.lock().unwrap().is_empty());
    assert!(r.hv.maps.lock().unwrap().is_empty());
    assert!(r.mem.host_mappings().unwrap().is_empty());
    assert!(r.bus.snapshot().unwrap().mmio().is_empty());
    assert_eq!(r.gpu.fault(), None);
    drop(r);
    assert!(weak.upgrade().is_none());
}

#[test]
fn quiesce_fences_callbacks_fast_paths_and_reset_without_poisoning() {
    let r = Rig::new();
    r.enable();
    r.add();
    assert!(route(&r));
    r.gpu.config_write(0x42, 2, 0x8000).unwrap();
    r.write(0x80c, 0);
    r.gpu.quiesce().unwrap();
    assert!(r.hv.bells.lock().unwrap().is_empty());
    assert!(!route(&r));
    assert!(r.gpu.reset().is_err());
    assert!(r.gpu.config_write(4, 2, 0).is_err());
    for addr in [REG + 32, REG + 0x808, PAGES] {
        assert_eq!(r.bus.mmio_write(Gpa(addr), &[1; 4]), Fault);
    }
    r.mock.host().raise_interrupt(0);
    r.mock.host().pool_remove(POOL, LEN as u64);
    r.gpu.flush_pool().unwrap();
    assert!(r.mem.pin_range(POOL, 1).is_ok());
    assert!(r.hv.messages().is_empty());
    assert_eq!(r.gpu.fault(), None);
    assert!(matches!(
        r.gpu.save_to(&mut std::io::sink()),
        Err(VmmError::VmState(_))
    ));
    r.gpu.resume().unwrap();
    r.gpu.resume().unwrap();
    r.gpu.flush_pool().unwrap();
    assert!(r.mem.pin_range(POOL, 1).is_err());
    r.add();
    assert!(r.hv.matches(REG + 32, 0));
    assert!(r.hv.matches(PAGES, 8));
    r.write(MockReimsGpuBackend::INTERRUPT, 1);
    assert_eq!(r.hv.messages().len(), 1);
    let pin = r.mem.pin_range(POOL, 1).unwrap();
    r.mock.host().pool_remove(POOL, LEN as u64);
    r.gpu
        .set_pool_flush_timeout(Duration::from_millis(25))
        .unwrap();
    assert!(matches!(r.gpu.quiesce(), Err(VmmError::VmState(_))));
    assert!(!r.mock.stopped());
    assert!(r.hv.matches(PAGES, 8));
    drop(pin);
    r.gpu.set_pool_flush_timeout(WAIT).unwrap();
    r.gpu.flush_pool().unwrap();
    r.gpu.quiesce().unwrap();
    r.gpu.resume().unwrap();
}

#[test]
fn malformed_tail_sparse_and_mapping_failure_restore_original_state() {
    let r = Rig::with(true, false, false, true);
    r.enable();
    assert!(route(&r));
    r.write(MockReimsGpuBackend::OPEN, 1);
    r.write(0x30, 0xcafe);
    r.write(0x808, 0x66);
    r.gpu.config_write(0x42, 2, 0x8000).unwrap();
    r.mock.host().raise_interrupt(0);
    r.mem.write_gpa(Gpa(REGION), &[42]).unwrap();
    let tail = Gpa(REGION + BAR2_REGION_SIZE - 1);
    r.mem.write_gpa(tail, &[43]).unwrap();
    // Different BARs, MSI-X, backend registers, one replacement and one
    // omitted nonzero chunk. A late failure must roll back all of them.
    let mut bytes = vec![0; 60];
    bytes[0] = 1;
    bytes[4] = 6;
    bytes[16..20].copy_from_slice(&((REG + 4096) as u32).to_le_bytes());
    bytes[24..28].copy_from_slice(&0x8000_0000u32.to_le_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes());
    bytes.resize(bytes.len() + LEN, 0x77);
    let next = bytes.len();
    bytes.extend_from_slice(&16384u32.to_le_bytes());
    bytes.resize(bytes.len() + 2048, 0);
    for case in 0..6 {
        let mut image = bytes.clone();
        let mut version = 1;
        match case {
            0 => version = 2,
            1 => image[56] = 2,
            2 => image[next..next + 4].fill(0),
            3 => image.truncate(image.len() - 1),
            4 => image.push(1),
            _ => r.hv.fail_map.store(true, Ordering::Release),
        }
        r.gpu.quiesce().unwrap();
        assert!(matches!(
            r.gpu.load_from(version, &mut image.as_slice()),
            Err(VmmError::VmState(_))
        ));
        assert!(r.mock.stopped());
        assert!(r.hv.bells.lock().unwrap().is_empty());
        r.gpu.resume().unwrap();
        assert_eq!(r.gpu.fault(), None);
        assert_eq!(r.gpu.config_read(0x10, 4).unwrap(), REG as u32);
        assert!(r.hv.matches(PAGES, 8));
        assert!(r.hv.matches(REG + 32, 0));
        assert_eq!(r.read(0x808), 0x66);
        assert_eq!(r.read(0xc00), 1);
        assert_eq!(r.read(0x30), 0xcafe);
        assert!(r.mock.scanouts_open());
        assert!(r.mem.pin_range(Gpa(SCAN), 1).is_ok());
        for (gpa, byte) in [(Gpa(REGION), 42), (tail, 43)] {
            let mut buf = [0];
            r.mem.read_gpa(gpa, &mut buf).unwrap();
            assert_eq!(buf, [byte]);
        }
    }
}

#[test]
fn partial_unbind_unwinds_and_failed_resume_is_retryable() {
    let r = Rig::new();
    r.enable();
    assert!(route(&r));
    r.hv.fail_unbind.store(true, Ordering::SeqCst);
    assert!(matches!(r.gpu.quiesce(), Err(VmmError::VmState(_))));
    assert!(!r.mock.stopped());
    assert!(r.hv.matches(REG + 32, 0));
    assert!(r.hv.matches(PAGES, 8));
    r.gpu.quiesce().unwrap();
    r.hv.fail_bind.store(true, Ordering::SeqCst);
    assert!(matches!(r.gpu.resume(), Err(VmmError::VmState(_))));
    assert!(r.mock.stopped());
    assert!(r.hv.bells.lock().unwrap().is_empty());
    assert_eq!(r.bus.mmio_write(Gpa(REG), &[0; 4]), Fault);
    r.gpu.resume().unwrap();
    assert!(r.hv.matches(REG + 32, 0));
    assert!(r.hv.matches(PAGES, 8));
    assert!(r.gpu.fault().is_none());
}

#[test]
fn restore_callbacks_publish_only_after_the_last_byte() {
    use std::io::{self, Read};
    struct Stream<'a> {
        r: &'a Rig,
        bytes: &'a [u8],
        injected: bool,
        duplicate: bool,
    }
    impl Read for Stream<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if !self.injected && self.bytes.len() <= 2049 {
                self.injected = true;
                assert!(route(self.r));
                self.r.mock.host().raise_interrupt(0);
                self.r.request(POOL);
                if self.duplicate {
                    request(self.r, POOL, 2 * LEN);
                }
                self.r.gpu.flush_pool().unwrap();
                assert!(self.r.hv.bells.lock().unwrap().is_empty());
                assert!(self.r.mem.pin_range(POOL, 1).is_err());
                assert_eq!(self.r.bus.mmio_write(Gpa(REG + 32), &[0; 4]), Fault);
                assert!(self.r.gpu.config_write(4, 2, 0).is_err());
                assert!(self.r.gpu.reset().is_err());
            }
            self.bytes.read(out)
        }
    }
    for (extra, duplicate) in [(true, false), (false, true), (false, false)] {
        let valid = !extra && !duplicate;
        let r = Rig::new();
        r.enable();
        r.gpu.config_write(0x42, 2, 0x8000).unwrap();
        r.write(0x80c, 0);
        r.gpu.quiesce().unwrap();
        let mut bytes = Vec::new();
        r.gpu.save_to(&mut bytes).unwrap();
        if extra {
            bytes.push(1);
        }
        let mut stream = Stream {
            r: &r,
            bytes: &bytes,
            injected: false,
            duplicate,
        };
        let result = r.gpu.load_from(1, &mut stream);
        assert!(stream.injected);
        assert_eq!(result.is_ok(), valid);
        assert!(r.hv.bells.lock().unwrap().is_empty());
        assert!(r.hv.messages().is_empty());
        assert_eq!(r.mem.pin_range(POOL, 1).is_ok(), valid);
        r.gpu.resume().unwrap();
        assert_eq!(r.hv.matches(PAGES, 8), valid);
        assert_eq!(r.hv.messages().len(), usize::from(valid));
        r.gpu.close().unwrap();
        assert!(r.hv.maps.lock().unwrap().is_empty());
    }
}
