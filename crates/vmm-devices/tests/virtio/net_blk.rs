use super::support::*;

#[test]
fn tx_split_header_would_block_retries_once() {
    let n = Arc::new(Nic::default());
    n.blocked.store(true, SeqCst);
    let g = Guest::net(n.clone());
    g.start();
    let mut data = vec![0; 12];
    data.extend(0..60);
    g.put(0x9000, &data);
    for (i, (off, len)) in [(0, 1), (1, 6), (7, 7), (14, 58)].into_iter().enumerate() {
        g.desc(
            base(1) + 16 * i as u64,
            0x9000 + off,
            len,
            u16::from(i != 3),
            i as u16 + 1,
        )
    }
    g.post(1, 0);
    g.kick(1);
    assert_eq!(g.idx(used(1)), 0);
    assert!(n.tx.lock().unwrap().is_empty());
    n.blocked.store(false, SeqCst);
    g.d.poll().unwrap();
    g.d.poll().unwrap();
    assert_eq!(g.idx(used(1)), 1);
    assert_eq!(g.len(1, 0), 0);
    assert_eq!(*n.tx.lock().unwrap(), [&data[12..]]);
}
#[test]
fn rx_single_buffer_split_header() {
    for merge in [0, 1 << 15] {
        let n = Arc::new(Nic::default());
        let g = Guest::net(n.clone());
        setup(&g.d, VERSION_1 | merge);
        n.rx.lock().unwrap().push_back(vec![0xbb; 60]);
        g.desc(base(0), 0x9000, 11, 3, 1);
        g.desc(base(0) + 16, 0xa000, 100, 2, 0);
        g.post(0, 0);
        g.kick(0);
        assert_eq!(g.len(0, 0), 72);
        assert_eq!(g.get(0x9000, 11), [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        assert_eq!(g.get(0xa000, 1), [0]);
        assert_eq!(g.get(0xa001, 60), [0xbb; 60]);
    }
}
#[test]
fn merged_rx_waits_for_all_heads() {
    let n = Arc::new(Nic::default());
    let g = Guest::net(n.clone());
    g.start();
    n.rx.lock().unwrap().push_back((0..60).collect());
    for i in 0..3 {
        assert_eq!(g.idx(used(0)), 0);
        g.desc(base(0) + 16 * i, 0x9000 + 32 * i, 32, 2, 0);
        g.post(0, i as u16);
        g.kick(0);
    }
    assert_eq!(g.idx(used(0)), 3);
    assert_eq!([g.len(0, 0), g.len(0, 1), g.len(0, 2)], [32, 32, 8]);
    assert_eq!(g.get(0x900a, 2), [3, 0]);
    assert_eq!(g.get(0x900c, 60), (0..60).collect::<Vec<u8>>());
}
#[test]
fn ctrl_mac_link_generation_and_receive_filter() {
    let n = Arc::new(Nic::default());
    let g = Guest::net(n.clone());
    g.start();
    assert_eq!(read(&g.d, 21, 1), 0);
    assert_eq!(g.submit(2, &[1, 1, 2, 8, 7, 6, 5, 4], 1), [0]);
    assert_eq!(*n.mac.lock().unwrap(), [2, 8, 7, 6, 5, 4]);
    assert_eq!(read(&g.d, DEVICE, 4), 0x06070802);
    assert_eq!(read(&g.d, 21, 1), 1);
    assert_eq!(g.submit(2, &[1, 1, 3, 8, 7, 6, 5, 4], 1), [1]);
    n.up.store(true, SeqCst);
    g.d.poll().unwrap();
    assert_eq!(read(&g.d, DEVICE + 6, 2), 1);
    assert_eq!(read(&g.d, 21, 1), 2);
    assert_eq!(g.submit(2, &[0, 0, 0], 1), [0]);
    g.desc(base(0), 0x9000, 100, 2, 0);
    g.post(0, 0);
    n.rx.lock().unwrap().push_back(vec![0; 60]);
    g.kick(0);
    assert_eq!(g.idx(used(0)), 0);
    assert_eq!(g.submit(2, &[0, 1, 1], 1), [0]);
    n.rx.lock().unwrap().push_back(vec![1; 60]);
    g.kick(0);
    assert_eq!(g.idx(used(0)), 1);
}
fn req(op: u32, sector: u64) -> Vec<u8> {
    let mut v = words(&[op, 0]);
    v.extend(sector.to_le_bytes());
    v
}
#[test]
fn block_split_in_out_flush_id_discard() {
    let disk = Disk::new(false);
    let g = Guest::block(disk.clone());
    g.start();
    assert_eq!(read(&g.d, DEVICE, 8), 8);
    let mut data = req(1, 1);
    data.extend([0x77; 512]);
    g.put(0x9000, &data);
    for (i, (off, len)) in [(0, 3), (3, 13), (16, 220), (236, 292)]
        .into_iter()
        .enumerate()
    {
        g.desc(base(0) + 16 * i as u64, 0x9000 + off, len, 1, i as u16 + 1);
    }
    g.desc(base(0) + 64, 0xa000, 1, 2, 0);
    g.post(0, 0);
    g.kick(0);
    assert_eq!(g.len(0, 0), 1);
    assert_eq!(g.get(0xa000, 1), [0]);
    assert_eq!(&disk.data.lock().unwrap()[512..1024], &[0x77; 512]);
    let read_req = req(0, 1);
    g.put(0x9000, &read_req);
    g.desc(base(0), 0x9000, 16, 1, 1);
    g.desc(base(0) + 16, 0xb000, 512, 3, 2);
    g.desc(base(0) + 32, 0xa000, 1, 2, 0);
    g.post(0, 0);
    g.kick(0);
    assert_eq!(g.len(0, 1), 513);
    assert_eq!(g.get(0xb000, 512), [0x77; 512]);
    assert_eq!(g.get(0xa000, 1), [0]);
    assert_eq!(g.submit(0, &req(4, 0), 1), [0]);
    assert_eq!(disk.flushes.load(SeqCst), 1);
    let id = g.submit(0, &req(8, 0), 21);
    assert_eq!(id[..20], ID);
    assert_eq!(id[20], 0);
    let mut discard = req(11, 0);
    discard.extend(words(&[1, 0, 1, 0]));
    assert_eq!(g.submit(0, &discard, 1), [0]);
    assert_eq!(g.submit(0, &req(0, 1), 513), [0; 513]);
}
#[test]
fn block_read_only_out_of_range_and_status_permissions() {
    let disk = Disk::new(true);
    let g = Guest::block(disk.clone());
    g.start();
    assert_ne!(g.d.offered_features() & (1 << 5), 0);
    let mut data = req(1, 0);
    data.extend([0x88; 512]);
    assert_eq!(g.submit(0, &data, 1), [1]);
    assert_eq!(g.submit(0, &req(0, u64::MAX), 513)[512], 1);
    assert_eq!(g.submit(0, &req(0, 8), 513)[512], 1);
    assert_eq!(g.submit(0, &req(99, 0), 1), [2]);
    g.put(0x9000, &req(0, 0));
    g.desc(base(0), 0x9000, 16, 0, 0);
    g.post(0, 0);
    assert!(g.d.notify(0).is_err());
    assert_eq!(g.get(0x9000, 16), req(0, 0));
    assert_eq!(g.idx(used(0)), 4);
}

#[test]
fn invalid_host_frames_do_not_consume_or_poison_rx() {
    let n = Arc::new(Nic::default());
    let g = Guest::net(n.clone());
    setup(&g.d, VERSION_1);
    g.desc(base(0), 0x9000, 1514, 2, 0);
    g.post(0, 0);
    for size in [2000, 13, 65536] {
        n.rx.lock().unwrap().push_back(vec![0xab; size]);
        g.kick(0);
        assert_eq!(read(&g.d, 20, 1), 15);
        assert_eq!(g.idx(used(0)), 0);
        assert_eq!(g.get(0x9000, 72), [0; 72]);
    }
    n.rx.lock().unwrap().push_back(vec![0x56; 60]);
    g.d.poll().unwrap();
    assert_eq!(g.idx(used(0)), 1);
    assert_eq!(g.get(0x900c, 60), [0x56; 60]);
}

#[test]
fn merged_rx_reuses_heads_after_frame_exceeds_full_ring() {
    let n = Arc::new(Nic::default());
    let g = Guest::net(n.clone());
    g.start();
    for i in 0..8 {
        g.desc(base(0) + 16 * i, 0x9000 + 32 * i, 32, 2, 0);
        g.post(0, i as u16);
    }
    n.rx.lock().unwrap().extend([vec![0; 2000], vec![3; 60]]);
    g.kick(0);
    assert_eq!(g.idx(used(0)), 3);
    assert_eq!(g.get(0x900c, 60), [3; 60]);
    assert_eq!(read(&g.d, 20, 1), 15);
}

#[test]
fn one_kick_drains_filtered_and_runt_frames_until_match() {
    let n = Arc::new(Nic::default());
    let g = Guest::net(n.clone());
    g.start();
    assert_eq!(g.submit(2, &[0, 0, 0], 1), [0]);
    g.desc(base(0), 0x9000, 100, 2, 0);
    g.post(0, 0);
    n.rx.lock()
        .unwrap()
        .extend([vec![0; 60], vec![1; 60], vec![0; 13], vec![0xff; 60]]);
    g.kick(0);
    assert_eq!(g.idx(used(0)), 1);
    assert_eq!(g.get(0x900c, 60), [0xff; 60]);
}

#[test]
fn reset_restores_configured_mac_on_both_sides() {
    let n = Arc::new(Nic::default());
    let g = Guest::net(n.clone());
    g.start();
    assert_eq!(g.submit(2, &[1, 1, 2, 1, 1, 1, 1, 1], 1), [0]);
    assert_ne!(*n.mac.lock().unwrap(), MAC);
    g.d.reset().unwrap();
    assert_eq!(*n.mac.lock().unwrap(), MAC);
    for (i, byte) in MAC.iter().enumerate() {
        assert_eq!(read(&g.d, DEVICE + i as u64, 1), u64::from(*byte));
    }
}

#[test]
fn unnegotiated_flush_forces_write_through_and_propagates_failure() {
    let disk = Disk::new(false);
    let g = Guest::block(disk.clone());
    setup(&g.d, VERSION_1);
    let mut write = req(1, 1);
    write.extend([0x71; 512]);
    assert_eq!(g.submit(0, &write, 1), [0]);
    assert_eq!(disk.flushes.load(SeqCst), 1);
    disk.flush_error.store(true, SeqCst);
    assert_eq!(g.submit(0, &write, 1), [1]);
    assert_eq!(disk.flushes.load(SeqCst), 2);
    write.pop();
    assert_eq!(g.submit(0, &write, 1), [1]);
    assert_eq!(disk.flushes.load(SeqCst), 2);
}
