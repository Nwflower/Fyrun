use super::support::*;
use vmm_contracts::{VsockAddr, VsockBackend, VsockOp, VsockPacket};

const CID: u64 = 0x1_0000_0003;
#[derive(Default)]
struct Router {
    cid: u64,
    sent: Mutex<Vec<VsockPacket>>,
    rx: Mutex<Option<VsockPacket>>,
    resets: AtomicUsize,
}
impl VsockBackend for Router {
    fn guest_cid(&self) -> u64 {
        self.cid
    }
    fn send_packet(&self, packet: VsockPacket) -> Res<()> {
        self.sent.lock().unwrap().push(packet);
        Ok(())
    }
    fn recv_packet(&self) -> Res<Option<VsockPacket>> {
        Ok(self.rx.lock().unwrap().take())
    }
    fn reset(&self) -> Res<()> {
        self.resets.fetch_add(1, SeqCst);
        *self.rx.lock().unwrap() = None;
        Ok(())
    }
}
fn make(cid: u64) -> (Guest, Arc<Router>) {
    let b = Arc::new(Router {
        cid,
        ..Router::default()
    });
    (
        Guest::new(|m, i| VirtioPci::vsock(m, i, 19, b.clone()).unwrap()),
        b,
    )
}

fn wire(src: u64, dst: u64) -> Vec<u8> {
    let mut v = src.to_le_bytes().to_vec();
    v.extend(dst.to_le_bytes());
    v.extend(words(&[8080, 42, 3, 0x0005_0001, 0, 65536, 9]));
    v.extend(b"abc");
    v
}

#[test]
fn pci_stream_scatter_and_irq() {
    for cid in 0..3 {
        assert!(
            VirtioPci::vsock(
                ram(),
                Arc::new(Irq::default()),
                19,
                Arc::new(Router {
                    cid,
                    ..Router::default()
                })
            )
            .is_err()
        );
    }
    let (g, b) = make(CID);
    let d = &g.d;
    assert_eq!(d.slot() as u8, 0x12);
    assert_eq!(d.config_read(0, 4).unwrap(), 0x1053_1af4);
    assert_eq!(d.config_read(46, 2).unwrap(), 0x1053);
    assert_eq!(d.config_read(0x90, 4).unwrap(), 8);
    d.config_write(16, 4, u32::MAX).unwrap();
    assert_eq!(d.bar0_gpa().unwrap(), (1 << 32) - BAR_SIZE);
    d.config_write(16, 4, 0x8000_0000).unwrap();
    setup(d, VERSION_1);
    assert_eq!(read(d, 18, 2), 3);
    assert_eq!(read(d, DEVICE, 8), CID);
    write(d, 0, 4, 1);
    assert_eq!(read(d, 4, 4), 1);
    g.put(0x8000, &wire(CID, 2));
    g.desc(base(1), 0x8000, 17, 1, 1);
    g.desc(base(1) + 16, 0x8011, 30, 0, 0);
    g.post(1, 0);
    g.kick(1);
    assert_eq!(g.len(1, 0), 0);
    assert_eq!(g.idx(used(1)), 1);
    assert_eq!(read(d, ISR, 1), 1);
    let mut p = b.sent.lock().unwrap().pop().unwrap();
    assert_eq!(
        p,
        VsockPacket {
            src: VsockAddr {
                cid: CID,
                port: 8080
            },
            dst: VsockAddr { cid: 2, port: 42 },
            op: VsockOp::Rw,
            flags: 0,
            buf_alloc: 65536,
            fwd_cnt: 9,
            payload: b"abc".to_vec()
        }
    );
    g.desc(base(0), 0x9000, 20, 3, 1);
    g.desc(base(0) + 16, 0x9014, 40, 2, 0);
    g.post(0, 0);
    g.kick(0);
    assert_eq!(g.idx(used(0)), 0);
    p.src.cid = 2;
    p.dst.cid = CID;
    *b.rx.lock().unwrap() = Some(p);
    d.poll().unwrap();
    assert_eq!(g.len(0, 0), 47);
    assert_eq!(g.get(0x9000, 47), wire(2, CID));
    assert_eq!(g.irq.lines.lock().unwrap().last(), Some(&true));
    assert_eq!(read(d, ISR, 1), 1);
}

#[test]
fn restore_preserves_cursors_and_emits_one_reset() {
    let (g, b) = make(CID);
    g.start();
    g.put(0x8000, &wire(CID, 2));
    g.desc(base(1), 0x8000, 47, 0, 0);
    g.post(1, 0);
    g.kick(1);
    g.put(0xa000, &[0xff; 8]);
    g.desc(base(2), 0xa000, 4, 2, 0);
    g.desc(base(2) + 16, 0xa004, 4, 2, 0);
    g.post(2, 0);
    g.post(2, 1);
    g.kick(2);
    assert_eq!(g.idx(used(2)), 0);
    g.d.quiesce().unwrap();
    let mut bytes = vec![];
    g.d.save_to(&mut bytes).unwrap();
    let mut repeat = vec![];
    g.d.save_to(&mut repeat).unwrap();
    assert_eq!(bytes, repeat);
    let (other, other_router) = make(7);
    other.d.quiesce().unwrap();
    assert!(other.d.load_from(1, &mut &bytes[..]).is_err());
    assert_eq!(other_router.resets.load(SeqCst), 0);
    g.d.load_from(1, &mut &bytes[..]).unwrap();
    assert_eq!(g.idx(used(2)), 0);
    g.d.resume().unwrap();
    g.d.poll().unwrap();
    assert_eq!(g.idx(used(2)), 1);
    assert_eq!(g.len(2, 0), 4);
    assert_eq!(g.get(0xa000, 8), words(&[0, u32::MAX]));
    assert_eq!(b.sent.lock().unwrap().len(), 1);
    assert_eq!(b.resets.load(SeqCst), 1);
    g.d.reset().unwrap();
    assert_eq!(b.resets.load(SeqCst), 2);
    g.put(avail(1) + 2, &[0; 2]);
    g.put(avail(2) + 2, &[0; 2]);
    g.put(used(2) + 2, &[0; 2]);
    g.start();
    g.post(2, 1);
    g.kick(2);
    assert_eq!(g.get(0xa004, 4), words(&[0]));
}

#[test]
fn invalid_tx_never_reaches_backend() {
    for (offset, value, len) in [
        (0, 2, 47),
        (24, 4, 47),
        (28, 2, 47),
        (30, 0, 47),
        (30, 7, 47),
        (24, 3, 43),
        (24, 65537, 44 + 65537),
    ] {
        let (g, b) = make(CID);
        g.start();
        g.put(0x8000, &wire(CID, 2));
        g.put(0x8000 + offset, &words(&[value]));
        g.desc(base(1), 0x8000, len, 0, 0);
        g.post(1, 0);
        assert!(g.d.notify(1).is_err());
        assert_eq!(g.idx(used(1)), 0);
        assert_ne!(read(&g.d, 20, 1) & u64::from(NEEDS_RESET), 0);
        assert!(b.sent.lock().unwrap().is_empty());
    }
}
