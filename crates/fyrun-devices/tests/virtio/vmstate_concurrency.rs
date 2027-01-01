use super::support::*;

use fyrun_types::PinnedGuestSlice;
use std::sync::Barrier;
fn save(d: &VirtioPci) -> Vec<u8> {
    let mut v = Vec::new();
    d.save_to(&mut v).unwrap();
    v
}
fn restore(d: &VirtioPci, b: &[u8]) -> Res<()> {
    d.load_from(1, &mut &b[..])
}
#[test]
fn all_endpoints_round_trip_and_reject_every_truncation_atomically() {
    let n = Arc::new(Nic::default());
    let net = Guest::net(n.clone());
    let out = Guest::sound(Audio::new(AudioDirection::Output));
    let input = Guest::sound(Audio::new(AudioDirection::Input));
    let disk = Guest::block(Disk::new(false));
    for g in [&net, &out, &input, &disk] {
        g.start();
        g.d.config_write(16, 4, 0xf0000000).unwrap();
        write(&g.d, 16, 2, 2);
        write(&g.d, TABLE + 32, 8, 0xfee00000);
        write(&g.d, TABLE + 40, 4, 91);
        write(&g.d, TABLE + 44, 4, 1);
        g.d.config_write(0x42, 2, 0x8000).unwrap();
    }
    n.up.store(true, SeqCst);
    net.d.poll().unwrap();
    assert_eq!(read(&net.d, PBA, 8), 4);
    start_pcm(&out, &params(64, 2, 5, 6));
    start_pcm(&input, &params(128, 2, 19, 7));
    disk.submit(0, &words(&[8, 0, 0, 0]), 21);
    let mut snapshots = vec![];
    for g in [&net, &out, &input, &disk] {
        let d = &g.d;
        d.quiesce().unwrap();
        let original = save(d);
        assert_eq!(original, save(d));
        for len in 0..original.len() {
            assert!(restore(d, &original[..len]).is_err());
            assert_eq!(save(d), original)
        }
        for i in 0..original.len() {
            let mut bad = original.clone();
            bad[i] ^= 1;
            assert!(restore(d, &bad).is_err());
            assert_eq!(save(d), original)
        }
        assert!(d.load_from(2, &mut &original[..]).is_err());
        assert_eq!(save(d), original);
        d.resume().unwrap();
        d.reset().unwrap();
        d.quiesce().unwrap();
        assert_ne!(save(d), original);
        restore(d, &original).unwrap();
        assert_eq!(save(d), original);
        snapshots.push(original);
    }
    assert!(restore(&input.d, &snapshots[1]).is_err());
    assert_eq!(save(&input.d), snapshots[2]);
    for g in [&net, &out, &input, &disk] {
        g.d.resume().unwrap()
    }
    write(&net.d, TABLE + 44, 4, 0);
    assert_eq!(net.irq.msgs.lock().unwrap()[0].data, 91);
    assert_eq!(read(&net.d, 21, 1), 1);
    assert_eq!(
        input.submit(3, &words(&[0]), 136)[128..],
        words(&[0x8000, 0])
    );
    assert_eq!(disk.submit(0, &words(&[8, 0, 0, 0]), 21)[..20], ID);
    assert_eq!(disk.idx(used(0)), 2);
}
#[test]
fn partial_merged_receive_survives_snapshot() {
    let n = Arc::new(Nic::default());
    let g = Guest::net(n.clone());
    g.start();
    n.rx.lock().unwrap().push_back(vec![9; 60]);
    g.desc(base(0), 0x9000, 32, 2, 0);
    g.post(0, 0);
    g.kick(0);
    g.d.quiesce().unwrap();
    let state = save(&g.d);
    g.d.resume().unwrap();
    g.d.reset().unwrap();
    g.d.quiesce().unwrap();
    restore(&g.d, &state).unwrap();
    g.d.resume().unwrap();
    g.desc(base(0) + 16, 0xa000, 40, 2, 0);
    g.post(0, 1);
    g.kick(0);
    assert_eq!(g.get(0xa000, 40), [9; 40]);
    assert_eq!(g.idx(used(0)), 2);
}
struct Reentrant {
    dev: Mutex<Weak<VirtioPci>>,
    barrier: Option<Barrier>,
}
impl NetBackend for Reentrant {
    fn send(&self, _: &[u8]) -> Res<SendOutcome> {
        let d = self.dev.lock().unwrap().upgrade().unwrap();
        assert_eq!(read(&d, 20, 1), 15);
        d.notify(0)?;
        assert!(d.quiesce().is_err());
        if let Some(gate) = &self.barrier {
            gate.wait();
            gate.wait();
        }
        Ok(SendOutcome::Sent)
    }
    fn receive(&self) -> Res<Option<Vec<u8>>> {
        Ok(None)
    }
    fn link_up(&self) -> Res<bool> {
        Ok(true)
    }
    fn set_mac(&self, mac: [u8; 6]) -> Res<()> {
        if let Some(d) = self.dev.lock().unwrap().upgrade() {
            // The backend can re-enter while the reset lock is dropped.
            assert_eq!(&read(&d, DEVICE, 8).to_le_bytes()[..6], &mac);
            assert_eq!(read(&d, DEVICE + 6, 2), 1);
            assert_eq!(
                d.config_read(0xa4, 4)?,
                u32::from_le_bytes(mac[..4].try_into().unwrap())
            );
        }
        Ok(())
    }
}
fn reentrant(block: bool) -> (Guest, Arc<Reentrant>) {
    let n = Arc::new(Reentrant {
        dev: Mutex::default(),
        barrier: block.then(|| Barrier::new(2)),
    });
    let g = Guest::net(n.clone());
    *n.dev.lock().unwrap() = Arc::downgrade(&g.d);
    *g.irq.reenter.lock().unwrap() = Arc::downgrade(&g.d);
    g.start();
    g.d.config_write(0x9c, 4, DEVICE as u32).unwrap();
    g.d.config_write(0xa0, 4, 4).unwrap();
    g.desc(base(1), 0x9000, 72, 0, 0);
    g.post(1, 0);
    (g, n)
}
#[test]
fn net_config_remains_visible_during_idle_reset() {
    let (g, _n) = reentrant(false);
    g.d.reset().unwrap();
    assert_eq!(read(&g.d, 20, 1), 0);
}
#[test]
fn callbacks_reenter_mmio_and_irq_ack_without_deadlock() {
    let (g, _n) = reentrant(false);
    g.kick(1);
    assert_eq!(g.idx(used(1)), 1);
    assert_eq!(*g.irq.lines.lock().unwrap(), [true, false]);
}
#[test]
fn reset_during_backend_cancels_used_and_irq() {
    let (g, n) = reentrant(true);
    let d = g.d.clone();
    let task = std::thread::spawn(move || d.notify(1));
    let gate = n.barrier.as_ref().unwrap();
    gate.wait();
    g.d.reset().unwrap();
    assert_ne!(read(&g.d, 20, 1), 0);
    gate.wait();
    task.join().unwrap().unwrap();
    assert_eq!(read(&g.d, 20, 1), 0);
    assert_eq!(g.idx(used(1)), 0);
    assert!(g.irq.lines.lock().unwrap().is_empty());
}
struct ResetMemory {
    inner: Arc<dyn GuestMemory>,
    dev: Mutex<Weak<VirtioPci>>,
    calls: AtomicUsize,
}
impl GuestMemory for ResetMemory {
    fn ram_size(&self) -> u64 {
        self.inner.ram_size()
    }
    fn read_gpa(&self, g: Gpa, b: &mut [u8]) -> Res<()> {
        self.inner.read_gpa(g, b)
    }
    fn write_gpa(&self, g: Gpa, b: &[u8]) -> Res<()> {
        self.inner.write_gpa(g, b)?;
        if self.calls.fetch_add(1, SeqCst) == 0 {
            self.dev.lock().unwrap().upgrade().unwrap().reset()?
        }
        Ok(())
    }
    fn load_u16_atomic(&self, g: Gpa) -> Res<u16> {
        self.inner.load_u16_atomic(g)
    }
    fn store_u16_atomic(&self, g: Gpa, v: u16) -> Res<()> {
        self.inner.store_u16_atomic(g, v)
    }
    fn pin_range(&self, g: Gpa, len: usize) -> Res<PinnedGuestSlice> {
        self.inner.pin_range(g, len)
    }
}
#[test]
fn reset_from_first_scatter_write_cancels_remaining_dma() {
    let m = ram();
    let irq = Arc::new(Irq::default());
    let trap = Arc::new(ResetMemory {
        inner: m.clone(),
        dev: Mutex::default(),
        calls: AtomicUsize::new(0),
    });
    let d =
        Arc::new(VirtioPci::block(trap.clone(), irq.clone(), 19, Disk::new(false), ID).unwrap());
    *trap.dev.lock().unwrap() = Arc::downgrade(&d);
    let g = Guest { m, d, irq };
    g.start();
    g.put(0x9000, &words(&[8, 0, 0, 0]));
    g.put(0xa100, &[0xcc; 11]);
    g.desc(base(0), 0x9000, 16, 1, 1);
    g.desc(base(0) + 16, 0xa000, 10, 3, 2);
    g.desc(base(0) + 32, 0xa100, 11, 2, 0);
    g.post(0, 0);
    g.kick(0);
    assert_eq!(trap.calls.load(SeqCst), 1);
    assert_eq!(g.get(0xa000, 10), ID[..10]);
    assert_eq!(g.get(0xa100, 11), [0xcc; 11]);
    assert_eq!(g.idx(used(0)), 0);
    assert_eq!(read(&g.d, 20, 1), 0);
}

#[test]
fn large_partial_capture_round_trip_exceeds_network_section_limit() {
    let audio = Audio::new(AudioDirection::Input);
    let g = Guest::sound(audio.clone());
    g.start();
    start_pcm(&g, &params(131072, 2, 19, 7));
    audio.limits.lock().unwrap().push_back(12288);
    g.desc(base(3), 0x9000, 4, 1, 1);
    g.desc(base(3) + 16, 0x40000, 131080, 2, 0);
    g.post(3, 0);
    g.kick(3);
    assert_eq!(g.idx(used(3)), 0);
    g.d.quiesce().unwrap();
    let snapshot = save(&g.d);
    assert!(snapshot.len() > 98304);
    assert!(restore(&g.d, &snapshot[..snapshot.len() - 1]).is_err());
    assert_eq!(snapshot, save(&g.d));
    restore(&g.d, &snapshot).unwrap();
    g.d.resume().unwrap();
    *audio.capture_byte.lock().unwrap() = 0x47;
    g.d.poll().unwrap();
    assert_eq!(g.len(3, 0), 131080);
    assert_eq!(g.get(0x40000, 98304), vec![0xa5; 98304]);
    assert_eq!(g.get(0x58000, 32768), vec![0x47; 32768]);
    assert_eq!(g.get(0x60000, 8), words(&[0x8000, 0]));
}
