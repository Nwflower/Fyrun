#![deny(unsafe_code)]
use super::support::*;
use fyrun_types::{BusAccessResult::Fault, VsockBackend, VsockPacket};

fn apple(role: u32, plaintext: bool, disk: Arc<Disk>) -> Guest {
    Guest::new(|m, i| {
        VirtioPci::block_with_profile(
            m,
            i,
            19,
            disk,
            ID,
            BlockProfile::AppleVmapple { role, plaintext },
        )
        .unwrap()
    })
}

#[test]
fn storage_profiles_and_vendor_capability_walk() -> Res<()> {
    let disk = Disk::new(false);
    let standard = Guest::block(disk.clone());
    standard.start();
    assert_eq!(standard.d.config_read(0, 4)?, 0x1042_1af4);
    assert_eq!(standard.d.config_read(0x90, 4)?, 48);
    assert_eq!(standard.d.config_read(0x95, 1)?, 0);
    assert_eq!(standard.d.mmio_read(DEVICE + 48, &mut [0]), Fault);
    assert_eq!(standard.submit(0, &words(&[65536, 0, 0, 0]), 1), [2]);
    assert_ne!(standard.d.offered_features() & 4, 0);
    assert_eq!(read(&standard.d, DEVICE + 12, 4), 126);
    assert_eq!(read(&standard.d, DEVICE + 34, 2), 1);
    for (role, plaintext) in [(1, true), (2, false)] {
        let g = apple(role, plaintext, disk.clone());
        let d = &g.d;
        g.start();
        assert_eq!(d.config_read(0, 4)?, 0x1a00_106b);
        assert_eq!(d.config_read(10, 2)?, 0x0100);
        assert_eq!(d.config_read(46, 2)?, 0x1100);
        assert_eq!(d.config_read(0x90, 4)?, 64);
        assert_eq!(read(d, DEVICE + 60, 4), u64::from(role));
        assert_eq!(d.mmio_read(DEVICE + 64, &mut [0]), Fault);
        for i in 0..48 {
            assert_eq!(read(d, DEVICE + i, 1), read(&standard.d, DEVICE + i, 1));
        }
        let mut cap = d.config_read(0x34, 1)?;
        for pos in [0x40, 0x50, 0x60, 0x74, 0x84, 0x94, 0xa8] {
            assert_eq!(cap, pos);
            cap = d.config_read(pos as u16 + 1, 1)?;
        }
        assert_eq!(cap, 0);
        d.config_write(0x9c, 4, DEVICE as u32 + 60)?;
        d.config_write(0xa0, 4, 4)?;
        assert_eq!(d.config_read(0xa4, 4)?, role);
        assert_eq!(d.config_read(0xa8, 4)?, 0x090e_0009);
        assert_eq!(d.config_read(0xac, 2)?, 0x106b);
        for i in 0..8 {
            assert_eq!(d.config_read(0xae + i, 1)?, u32::from(i == 0 && plaintext));
        }
    }
    assert!(
        VirtioPci::block_with_profile(
            ram(),
            Arc::new(Irq::default()),
            19,
            disk,
            ID,
            BlockProfile::AppleVmapple {
                role: 0,
                plaintext: true
            }
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn barrier_flush_and_snapshot_identity() -> Res<()> {
    let disk = Disk::new(false);
    let g = apple(1, true, disk.clone());
    setup(&g.d, VERSION_1);
    let mut req = words(&[0x10000, 0, 0, 0]);
    assert_eq!(g.submit(0, &req, 1), [0]);
    disk.flush_error.store(true, SeqCst);
    assert_eq!(g.submit(0, &req, 1), [1]);
    req.push(0);
    assert_eq!(g.submit(0, &req, 1), [1]);
    assert_eq!(disk.flushes.load(SeqCst), 2);
    let mut state = vec![];
    g.d.save_to(&mut state)?;
    for other in [
        apple(2, true, disk.clone()),
        apple(1, false, disk.clone()),
        Guest::block(disk),
    ] {
        other.d.quiesce()?;
        assert!(other.d.load_from(1, &mut &state[..]).is_err());
    }
    Ok(())
}

struct Socket;
impl VsockBackend for Socket {
    fn guest_cid(&self) -> u64 {
        3
    }
    fn send_packet(&self, _: VsockPacket) -> Res<()> {
        Err(VmmError::Device("unexpected send".into()))
    }
    fn recv_packet(&self) -> Res<Option<VsockPacket>> {
        Ok(None)
    }
    fn reset(&self) -> Res<()> {
        Ok(())
    }
}

#[test]
fn modern_vsock_and_net_configuration() -> Res<()> {
    let d = VirtioPci::vsock(ram(), Arc::new(Irq::default()), 19, Arc::new(Socket))?;
    assert_eq!(d.config_read(46, 2)?, 0x1053);
    let g = Guest::net(Arc::new(Nic::default()));
    let f = 7 | 1 << 11 | 1 << 12 | 1 << 17;
    assert_eq!(g.d.offered_features() & f, f);
    setup(&g.d, VERSION_1 | f);
    assert_eq!(g.d.config_read(0x90, 4)?, 17);
    assert_eq!(read(&g.d, DEVICE + 8, 2), 1);
    assert_eq!(read(&g.d, DEVICE + 10, 2), 1500);
    assert_eq!(g.d.offered_features() & (1 << 63), 0);
    assert_eq!(read(&g.d, DEVICE + 12, 4), u64::from(u32::MAX));
    assert_eq!(read(&g.d, DEVICE + 16, 1), 0xff);
    assert_eq!(g.d.mmio_read(DEVICE + 17, &mut [0]), Fault);
    Ok(())
}

fn post_tx(g: &Guest, i: u16, data: &[u8]) {
    let addr = 0x9000 + u64::from(i) * 0x1000;
    g.put(addr, data);
    g.desc(base(1) + u64::from(i) * 16, addr, data.len() as u32, 0, 0);
    g.post(1, i);
}

fn post_rx(g: &Guest, i: u16) {
    g.desc(
        base(0) + u64::from(i) * 16,
        0x5000 + u64::from(i) * 256,
        256,
        2,
        0,
    );
    g.post(0, i);
}

#[derive(Default)]
struct Batched {
    nic: Nic,
    tx_calls: Mutex<Vec<usize>>,
    rx_calls: AtomicUsize,
    budget: AtomicUsize,
    native: AtomicBool,
    ops: Mutex<Vec<TxOffload>>,
}

impl NetBackend for Batched {
    fn send(&self, frame: &[u8]) -> Res<SendOutcome> {
        if self
            .budget
            .try_update(SeqCst, SeqCst, |x| x.checked_sub(1))
            .is_err()
        {
            return Ok(SendOutcome::WouldBlock);
        }
        self.nic.send(frame)
    }
    fn receive(&self) -> Res<Option<Vec<u8>>> {
        self.nic.receive()
    }
    fn link_up(&self) -> Res<bool> {
        Ok(true)
    }
    fn set_mac(&self, mac: [u8; 6]) -> Res<()> {
        self.nic.set_mac(mac)
    }
    fn supports_tx_offload(&self, _: TxOffload) -> bool {
        self.native.load(SeqCst)
    }
    fn send_batch(&self, frames: &[TxFrame<'_>]) -> Res<usize> {
        self.tx_calls.lock().unwrap().push(frames.len());
        for (i, frame) in frames.iter().enumerate() {
            if self.send(frame.bytes)? == SendOutcome::WouldBlock {
                return Ok(i);
            }
            if let Some(op) = frame.offload {
                self.ops.lock().unwrap().push(op);
            }
        }
        Ok(frames.len())
    }
    fn receive_batch(
        &self,
        limit: usize,
        deliver: &mut dyn FnMut(Vec<u8>, bool) -> Res<bool>,
    ) -> Res<()> {
        self.rx_calls.fetch_add(1, SeqCst);
        for _ in 0..limit {
            let Some(frame) = self.receive()? else { break };
            if !deliver(frame, true)? {
                break;
            }
        }
        Ok(())
    }
}

fn round_trip(g: &Guest) -> Res<()> {
    let mut state = vec![];
    g.d.save_to(&mut state)?;
    g.d.reset()?;
    g.d.quiesce()?;
    g.d.load_from(1, &mut &state[..])?;
    g.d.resume()
}

#[test]
fn batched_prefix_and_guest_checksum_control() -> Res<()> {
    let n = Arc::new(Batched::default());
    let g = Guest::net(n.clone());
    g.start();
    for i in 0..3 {
        post_rx(&g, i);
        n.nic.rx.lock().unwrap().push_back(vec![i as u8; 60]);
        let mut tx = vec![0; 12];
        tx.extend([i as u8; 60]);
        post_tx(&g, i, &tx);
    }
    n.budget.store(2, SeqCst);
    g.d.poll()?;
    assert_eq!(g.idx(used(0)), 3);
    assert_eq!(g.idx(used(1)), 2);
    assert_eq!(n.rx_calls.load(SeqCst), 1);
    assert_eq!(*n.tx_calls.lock().unwrap(), [3, 1]);
    for i in 0..3 {
        assert_eq!(g.get(0x5000 + 256 * i, 1), [2]);
        assert_eq!(g.get(0x500c + 256 * i, 60), [i as u8; 60]);
    }
    n.budget.store(1, SeqCst);
    g.d.poll()?;
    assert_eq!(g.idx(used(1)), 3);
    assert_eq!(
        *n.nic.tx.lock().unwrap(),
        [vec![0; 60], vec![1; 60], vec![2; 60]]
    );
    let mut cmd = [5, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    assert_eq!(g.submit(2, &cmd, 1), [0]);
    round_trip(&g)?;
    cmd[2] = 1;
    assert_eq!(g.submit(2, &cmd, 1), [1]);
    post_rx(&g, 3);
    n.nic.rx.lock().unwrap().push_back(vec![3; 60]);
    g.kick(0);
    assert_eq!(g.get(0x5300, 1), [0]);
    cmd[2] = 2;
    assert_eq!(g.submit(2, &cmd, 1), [0]);
    post_rx(&g, 4);
    n.nic.rx.lock().unwrap().push_back(vec![4; 60]);
    g.kick(0);
    assert_eq!(g.get(0x5400, 1), [2]);
    Ok(())
}

fn tso(v6: bool) -> Vec<u8> {
    let tcp = if v6 { 54 } else { 34 };
    let mut bytes = vec![
        1,
        if v6 { 4 } else { 1 },
        tcp + 20,
        0,
        3,
        0,
        tcp,
        0,
        16,
        0,
        0,
        0,
    ];
    bytes.resize(12 + tcp as usize + 20, 0);
    let f = &mut bytes[12..];
    if v6 {
        f[12..14].copy_from_slice(&[0x86, 0xdd]);
        f[14] = 0x60;
        f[20] = 6;
        f[37] = 1;
        f[53] = 2;
    } else {
        f[12] = 8;
        f[14] = 0x45;
        f[23] = 6;
        f[29] = 1;
        f[33] = 2;
    }
    f[tcp as usize + 12] = 0x50;
    f[tcp as usize + 13] = 0x19;
    bytes.extend(1..=7);
    bytes
}

fn sum(bytes: &[u8], seed: u32) -> u32 {
    let mut s = seed;
    for w in bytes.chunks(2) {
        s += u32::from(w[0]) * 256 + u32::from(w.get(1).copied().unwrap_or_default());
        s = (s & 65535) + (s >> 16);
    }
    s
}

#[test]
fn software_tso_checksums_and_retry_after_snapshot() -> Res<()> {
    for v6 in [false, true] {
        let n = Arc::new(Batched::default());
        let g = Guest::net(n.clone());
        g.start();
        post_tx(&g, 0, &tso(v6));
        g.kick(1);
        assert_eq!(g.idx(used(1)), 0);
        n.budget.store(1, SeqCst);
        g.d.poll()?;
        assert_eq!(g.idx(used(1)), 0);
        round_trip(&g)?;
        n.budget.store(2, SeqCst);
        g.d.poll()?;
        assert_eq!(g.idx(used(1)), 1);
        let packets = n.nic.tx.lock().unwrap();
        assert_eq!(packets.len(), 3);
        let tcp = if v6 { 54 } else { 34 };
        for (i, p) in packets.iter().enumerate() {
            assert_eq!(p[tcp + 7], 3 * i as u8);
            assert_eq!(p[tcp + 13], if i == 2 { 0x19 } else { 0x10 });
            assert_eq!(sum(&p[tcp..], 9 + (p.len() - tcp) as u32), 65535);
            assert_eq!(
                &p[tcp + 20..],
                &[1, 2, 3, 4, 5, 6, 7][3 * i..(3 * i + 3).min(7)]
            );
            if v6 {
                assert_eq!(p[19] as usize, p.len() - 54);
            } else {
                assert_eq!(p[17] as usize, p.len() - 14);
                assert_eq!(p[19], i as u8);
                assert_eq!(sum(&p[14..34], 0), 65535);
            }
        }
    }
    Ok(())
}

#[test]
fn software_tso_respects_fifo_and_work_budget() -> Res<()> {
    let n = Arc::new(Nic::default());
    let g = Guest::net(n.clone());
    g.start();
    let mut data = tso(false);
    data[4] = 1;
    data.extend(8..=65);
    post_tx(&g, 0, &[0; 72]);
    post_tx(&g, 1, &data);
    post_tx(&g, 2, &[0; 72]);
    g.kick(1);
    assert_eq!(g.idx(used(1)), 1);
    assert_eq!(n.tx.lock().unwrap().len(), 65);
    g.d.poll()?;
    assert_eq!(g.idx(used(1)), 3);
    let frames = n.tx.lock().unwrap();
    assert_eq!(frames.len(), 67);
    assert_eq!(frames[0], [0; 60]);
    assert_eq!(frames[66], [0; 60]);
    for (i, frame) in frames[1..66].iter().enumerate() {
        assert_eq!(frame[54], (i + 1) as u8);
    }
    Ok(())
}

#[test]
fn checksum_only_and_native_offload() {
    let legacy = Arc::new(Nic::default());
    let guest = Guest::net(legacy.clone());
    setup(&guest.d, VERSION_1 | 1);
    let mut tx = vec![1, 0, 0, 0, 0, 0, 14, 0, 2, 0, 0, 0];
    tx.extend([0; 14]);
    tx.extend([0x12, 0x34, 0, 1, 0x56]);
    post_tx(&guest, 0, &tx);
    guest.kick(1);
    assert_eq!(
        &legacy.tx.lock().unwrap()[0][16..18],
        &0x97cau16.to_be_bytes()
    );

    let n = Arc::new(Batched::default());
    n.native.store(true, SeqCst);
    n.budget.store(3, SeqCst);
    let g = Guest::net(n.clone());
    g.start();
    post_tx(&g, 0, &tx);
    post_tx(&g, 1, &tso(false));
    post_tx(&g, 2, &tso(true));
    g.kick(1);
    assert_eq!(*n.tx_calls.lock().unwrap(), [3]);
    let ops = n.ops.lock().unwrap();
    assert_eq!(ops[0].checksum_start, 14);
    assert!(ops[0].tcp.is_none());
    assert_eq!(ops[1].tcp.unwrap().header_len, 54);
    assert!(ops[2].tcp.unwrap().ipv6);
}

#[test]
fn bad_offload_requests_fault_before_send() {
    for (field, byte) in [
        (0, 0),
        (0, 2),
        (1, 3),
        (2, 255),
        (4, 0),
        (7, 255),
        (9, 255),
        (10, 1),
        (58, 0),
    ] {
        let n = Arc::new(Nic::default());
        let g = Guest::net(n.clone());
        g.start();
        let mut data = tso(false);
        data[field] = byte;
        post_tx(&g, 0, &data);
        assert!(g.d.notify(1).is_err());
        assert!(n.tx.lock().unwrap().is_empty());
        assert_eq!(g.idx(used(1)), 0);
    }
    for f in [0, 1, 1 | (1 << 12)] {
        let g = Guest::net(Arc::new(Nic::default()));
        setup(&g.d, VERSION_1 | f);
        post_tx(&g, 0, &tso(false));
        assert!(g.d.notify(1).is_err());
    }
}
