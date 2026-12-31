use super::support::*;
use std::{
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicUsize, Ordering::SeqCst},
        mpsc,
    },
    thread,
    time::Duration,
};
use vmm_contracts::{
    BusAccessResult::{Fault, Handled},
    MmioHandler, VmStateCodec,
};
use vmm_devices::nvme::NvmeController;

const TIMEOUT: Duration = Duration::from_secs(5);

fn save(dev: &NvmeController) -> Vec<u8> {
    let mut bytes = Vec::new();
    dev.save_to(&mut bytes).unwrap();
    bytes
}

#[test]
fn restore_active_queues_phase_features_pci_and_pending_msix() {
    let mut g = Guest::new(false, true);
    assert_eq!(g.dev.device_kind(), "nvme");
    assert_eq!(g.dev.state_version(), 1);
    assert!(g.dev.save_to(&mut Vec::new()).is_err());
    g.dev.config_write(0x10, 4, 0xe1000000).unwrap();
    g.dev.config_write(0x82, 2, 0x8000).unwrap();
    g.vector(0, false);
    g.vector(1, true);
    g.vector(2, false);
    g.run(0, cmd(9, 0, 0, 7, 0x10001), 0);
    g.run(0, cmd(9, 0, 0, 8, 0x102), 0);
    g.create(1, 1);
    g.create(2, 2);
    for _ in 0..DEPTH {
        g.run(2, cmd(0, 1, 0, 0, 0), 0);
    }
    g.submit(1, cmd(0, 1, 0, 0, 0));
    g.write(0x0c, 0x55);
    g.dev.check_save_ready().unwrap();
    g.dev.quiesce().unwrap();
    assert_eq!(g.dev.mmio_write(0x14, &[0; 4]), Fault);
    assert!(g.dev.config_write(4, 2, 0).is_err());
    let bytes = save(&g.dev);
    assert_eq!(save(&g.dev), bytes);
    g.irq = Arc::new(Sink::default());
    g.dev =
        Arc::new(NvmeController::new(g.mem.clone(), g.disk.clone(), g.irq.clone(), 19).unwrap());
    g.dev.quiesce().unwrap();
    g.dev.load_from(1, &mut bytes.as_slice()).unwrap();
    assert_eq!(save(&g.dev), bytes);
    g.dev.resume().unwrap();
    assert_eq!(g.read(0x10), 0x55);
    assert_eq!(g.dev.pci_config().unwrap().bar0_gpa(), 0xe1000000);
    assert_eq!(g.read(PBA), 2);
    g.write(TABLE + 28, 0);
    assert_eq!(g.irq.messages.lock().unwrap()[0].data, 0x41);
    g.reap(1, 0);
    assert_eq!(g.run(0, cmd(10, 0, 0, 8, 0), 0), 0x102);
    assert_eq!(g.run(0, cmd(10, 0, 0, 7, 0), 0), 0x10001);
    g.put(0x30000, &[0xac; 512]);
    g.run(1, cmd(1, 1, 0x30000, 3, 0), 0);
    g.run(2, cmd(2, 1, 0x31000, 3, 0), 0);
    assert_eq!(g.bytes(0x31000, 512), [0xac; 512]);
    assert_eq!(g.irq.messages.lock().unwrap().last().unwrap().data, 0x42);
}

#[test]
fn every_truncation_wrong_version_crc_and_invalid_queue_are_transactional() {
    let mut g = Guest::new(false, true);
    g.create(16, 0);
    g.submit(16, cmd(0, 1, 0, 0, 0));
    g.dev.quiesce().unwrap();
    let bytes = save(&g.dev);
    for n in 0..bytes.len() {
        assert!(
            g.dev.load_from(1, &mut &bytes[..n]).is_err(),
            "accepted {n}"
        );
        assert_eq!(save(&g.dev), bytes);
    }
    assert!(g.dev.load_from(2, &mut bytes.as_slice()).is_err());
    let mut extra = bytes.clone();
    extra.push(0);
    assert!(g.dev.load_from(1, &mut extra.as_slice()).is_err());
    assert_eq!(save(&g.dev), bytes);
    let mut bad = bytes.clone();
    bad[42] ^= 1;
    assert!(g.dev.load_from(1, &mut bad.as_slice()).is_err());
    // QID 16 is the last 34-byte record. Reseal to exercise semantic validation.
    for (field, value) in [(8, 1), (10, 8), (14, 17), (24, 65), (30, 17)] {
        let mut bad = bytes.clone();
        let end = bad.len() - 4;
        bad[end - 34 + field] = value;
        let mut crc = u32::MAX;
        for byte in &bad[..end] {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = if crc & 1 == 0 {
                    crc >> 1
                } else {
                    (crc >> 1) ^ 0xedb88320
                };
            }
        }
        bad[end..].copy_from_slice(&(!crc).to_le_bytes());
        assert!(g.dev.load_from(1, &mut bad.as_slice()).is_err());
        assert_eq!(save(&g.dev), bytes);
    }
    g.dev.resume().unwrap();
    g.reap(16, 0);
    g.run(16, cmd(0, 1, 0, 0, 0), 0);
}

#[test]
fn bus_master_stalled_work_and_intx_resume_once() {
    let mut g = Guest::new(false, false);
    g.create(1, 0);
    g.submit(1, cmd(0, 1, 0, 0, 0));
    g.dev.config_write(4, 2, 2).unwrap();
    g.submit(1, cmd(0, 1, 0, 0, 0));
    g.dev.quiesce().unwrap();
    let bytes = save(&g.dev);
    g.dev.resume().unwrap();
    g.write(0x14, 0);
    assert!(!g.irq.high.load(SeqCst));
    g.dev.quiesce().unwrap();
    g.dev.load_from(1, &mut bytes.as_slice()).unwrap();
    g.dev.resume().unwrap();
    assert!(g.irq.high.load(SeqCst));
    g.reap(1, 0);
    assert!(!g.irq.high.load(SeqCst));
    g.dev.config_write(4, 2, 6).unwrap();
    g.reap(1, 0);
    assert_eq!(g.disk.flushes.load(SeqCst), 4);
}

#[test]
fn backend_and_both_interrupt_callbacks_can_reenter_mmio_and_config() {
    let mut g = Guest::new(false, true);
    g.create(1, 0);
    let dev = Arc::downgrade(&g.dev);
    let calls = Arc::new(AtomicUsize::default());
    let count = calls.clone();
    let hook: Hook = Arc::new(move || {
        let d = dev.upgrade().unwrap();
        assert_eq!(d.config_read(4, 2).unwrap(), 6);
        let mut b = [0; 4];
        assert_eq!(d.mmio_read(0x1c, &mut b), Handled);
        assert_eq!(u32::from_le_bytes(b), 1);
        assert_eq!(d.mmio_write(0x10, &[0; 4]), Handled);
        d.config_write(0x3c, 1, 19).unwrap();
        count.fetch_add(1, SeqCst);
    });
    *g.disk.hook.lock().unwrap() = Some(hook.clone());
    *g.irq.hook.lock().unwrap() = Some(hook);
    let (tx, rx) = mpsc::channel();
    let worker = thread::spawn(move || {
        g.run(1, cmd(2, 1, 0x30000, 0, 0), 0);
        g.vector(0, false);
        g.dev.config_write(0x82, 2, 0x8000).unwrap();
        g.run(1, cmd(2, 1, 0x30000, 0, 0), 0);
        tx.send(()).unwrap();
    });
    rx.recv_timeout(TIMEOUT).unwrap();
    worker.join().unwrap();
    assert_eq!(calls.load(SeqCst), 5);
}

#[derive(Default)]
struct Gate {
    released: Mutex<bool>,
    cv: Condvar,
}

impl Gate {
    fn install(g: &Guest) -> (Arc<Self>, mpsc::Receiver<()>) {
        let gate = Arc::new(Self::default());
        let wait = gate.clone();
        let (tx, rx) = mpsc::channel();
        *g.disk.hook.lock().unwrap() = Some(Arc::new(move || {
            tx.send(()).unwrap();
            let guard = wait.released.lock().unwrap();
            let (released, _) = wait.cv.wait_timeout_while(guard, TIMEOUT, |x| !*x).unwrap();
            assert!(*released);
        }));
        (gate, rx)
    }
    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.cv.notify_all();
    }
}

fn start(g: &mut Guest, id: usize) -> thread::JoinHandle<()> {
    let tail = g.prepare(id, cmd(2, 1, 0x30000 + id as u32 * 4096, 0, 0));
    let dev = g.dev.clone();
    thread::spawn(move || assert_eq!(dev.mmio_write(db(id), &tail.to_le_bytes()), Handled))
}

#[test]
fn three_independent_cqs_run_in_parallel_and_quiesce_drains_all() {
    let mut g = Guest::new(false, true);
    for id in [1, 2, 16] {
        g.create(id, 0);
    }
    let (gate, entered) = Gate::install(&g);
    let workers = [1, 2, 16].map(|id| start(&mut g, id));
    for _ in 0..3 {
        entered.recv_timeout(TIMEOUT).unwrap();
    }
    let dev = g.dev.clone();
    let (tx, rx) = mpsc::channel();
    let drain = thread::spawn(move || tx.send(dev.quiesce()).unwrap());
    assert_eq!(
        rx.recv_timeout(Duration::from_millis(50)),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
    assert_eq!(g.disk.flushes.load(SeqCst), 0);
    gate.release();
    rx.recv_timeout(TIMEOUT).unwrap().unwrap();
    drain.join().unwrap();
    for w in workers {
        w.join().unwrap();
    }
    assert_eq!(g.disk.flushes.load(SeqCst), 1);
    g.dev.resume().unwrap();
    for id in [1, 2, 16] {
        g.reap(id, 0);
    }
    g.disk.fail.store(true, SeqCst);
    assert!(g.dev.quiesce().is_err());
    g.run(1, cmd(0, 1, 0, 0, 0), 0);
}

#[test]
fn reset_drops_in_flight_read_dma_completion_and_irq() {
    let mut g = Guest::new(false, true);
    g.create(1, 0);
    g.put(0x31000, &[0xcc; 512]);
    let (gate, entered) = Gate::install(&g);
    let w = start(&mut g, 1);
    entered.recv_timeout(TIMEOUT).unwrap();
    g.write(0x14, 0);
    g.write(0x14, CC);
    gate.release();
    w.join().unwrap();
    assert_eq!(g.bytes(0x31000, 512), [0xcc; 512]);
    assert_eq!(g.bytes(cq(1), 16), [0; 16]);
    assert_eq!(g.read(0x1c), 1);
    assert!(!g.irq.high.load(SeqCst));
    g.submitted.fill(0);
    g.consumed.fill(0);
    g.create(1, 0);
    g.run(1, cmd(0, 1, 0, 0, 0), 0);
}

#[test]
fn guest_memory_reenters_during_scatter_and_resets_before_second_page() {
    use vmm_contracts::{Gpa, GuestMemory, PinnedGuestSlice, VmmError};
    struct Memory {
        inner: Arc<dyn GuestMemory>,
        reset: Mutex<Option<Hook>>,
    }
    impl GuestMemory for Memory {
        fn ram_size(&self) -> u64 {
            self.inner.ram_size()
        }
        fn read_gpa(&self, gpa: Gpa, dst: &mut [u8]) -> Result<(), VmmError> {
            self.inner.read_gpa(gpa, dst)
        }
        fn write_gpa(&self, gpa: Gpa, src: &[u8]) -> Result<(), VmmError> {
            self.inner.write_gpa(gpa, src)?;
            if gpa.0 == 0x30f00 {
                let callback = self.reset.lock().unwrap().take().unwrap();
                callback();
            }
            Ok(())
        }
        fn load_u16_atomic(&self, gpa: Gpa) -> Result<u16, VmmError> {
            self.inner.load_u16_atomic(gpa)
        }
        fn store_u16_atomic(&self, gpa: Gpa, value: u16) -> Result<(), VmmError> {
            self.inner.store_u16_atomic(gpa, value)
        }
        fn pin_range(&self, gpa: Gpa, len: usize) -> Result<PinnedGuestSlice, VmmError> {
            self.inner.pin_range(gpa, len)
        }
    }
    let mut g = Guest::new(false, true);
    g.create(1, 0);
    g.dev.quiesce().unwrap();
    let bytes = save(&g.dev);
    let mem = Arc::new(Memory {
        inner: g.mem.clone(),
        reset: Mutex::default(),
    });
    g.dev = Arc::new(NvmeController::new(mem.clone(), g.disk.clone(), g.irq.clone(), 19).unwrap());
    g.dev.quiesce().unwrap();
    g.dev.load_from(1, &mut bytes.as_slice()).unwrap();
    g.dev.resume().unwrap();
    let dev = Arc::downgrade(&g.dev);
    *mem.reset.lock().unwrap() = Some(Arc::new(move || {
        assert_eq!(dev.upgrade().unwrap().mmio_write(0x14, &[0; 4]), Handled);
    }));
    g.put(0x30f00, &[0xaa; 512]);
    let mut read = cmd(2, 1, 0x30f00, 0, 0);
    read[8] = 0x31000;
    g.submit(1, read);
    assert_eq!(g.read(0x1c), 0);
    assert_eq!(g.bytes(0x30f00, 256), [0; 256]);
    assert_eq!(g.bytes(0x31000, 256), [0xaa; 256]);
    assert_eq!(g.bytes(cq(1), 16), [0; 16]);
    assert!(!g.irq.high.load(SeqCst));
}
