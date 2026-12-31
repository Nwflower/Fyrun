use super::support::*;

#[test]
fn modern_functions_capabilities_bar_probe_and_pci_cfg() {
    for (g, slot, id, n) in [
        (Guest::net(Arc::new(Nic::default())), 3, 0x1041, 3),
        (Guest::block(Disk::new(false)), 6, 0x1042, 1),
        (
            Guest::sound(Audio::new(AudioDirection::Output)),
            7,
            0x1059,
            4,
        ),
        (
            Guest::sound(Audio::new(AudioDirection::Input)),
            8,
            0x1059,
            4,
        ),
    ] {
        let d = &g.d;
        assert_eq!(d.slot() as u8, slot);
        assert_eq!(d.config_read(0, 4).unwrap(), id << 16 | 0x1af4);
        let mut ptr = d.config_read(0x34, 1).unwrap() as u16;
        for (kind, off) in [
            (0, TABLE),
            (1, COMMON),
            (2, NOTIFY),
            (3, ISR),
            (4, DEVICE),
            (5, 0),
        ] {
            assert_eq!(
                d.config_read(ptr, 1).unwrap(),
                if kind == 0 { 0x11 } else { 9 }
            );
            if kind != 0 {
                assert_eq!(d.config_read(ptr + 3, 1).unwrap(), kind)
            }
            assert_eq!(
                d.config_read(ptr + if kind == 0 { 4 } else { 8 }, 4)
                    .unwrap(),
                off as u32
            );
            ptr = d.config_read(ptr + 1, 1).unwrap() as u16;
        }
        assert_eq!(ptr, 0);
        assert_eq!(d.config_read(0x70, 4).unwrap(), 4);
        d.config_write(16, 4, u32::MAX).unwrap();
        assert_eq!(d.bar0_gpa().unwrap(), 0xffff_8000);
        d.config_write(0x9c, 4, 18).unwrap();
        d.config_write(0xa0, 4, 2).unwrap();
        assert_eq!(d.config_read(0xa4, 2).unwrap(), n);
        d.config_write(0x9c, 4, 22).unwrap();
        d.config_write(0xa4, 2, 1).unwrap();
        assert_eq!(d.config_read(0xa4, 2).unwrap(), 1);
        d.config_write(0x98, 1, 2).unwrap();
        assert!(d.config_read(0xa4, 2).is_err());
    }
}
#[test]
fn status_rejects_missing_version_and_invalid_feature_dependencies() {
    let g = Guest::net(Arc::new(Nic::default()));
    let d = &g.d;
    d.config_write(4, 2, 6).unwrap();
    for bad in [2, 4, 8, 11, 15, 64] {
        write(d, 20, 1, bad);
        assert_eq!(read(d, 20, 1), 0)
    }
    write(d, 20, 1, 1);
    write(d, 20, 1, 3);
    write(d, 20, 1, 11);
    assert_eq!(read(d, 20, 1), 3);
    write(d, 8, 4, 1);
    write(d, 12, 4, 1);
    write(d, 8, 4, 0);
    for invalid in [1 << 11, 1 << 12, 1 << 18, 1 << 23] {
        write(d, 12, 4, invalid);
        write(d, 20, 1, 11);
        assert_eq!(read(d, 20, 1), 3);
    }
    write(d, 12, 4, 0);
    write(d, 20, 1, 11);
    write(d, 20, 1, 15);
    write(d, 20, 1, 143);
    assert_eq!(read(d, 20, 1), 143);
    write(d, 20, 1, 0);
    assert_eq!(read(d, 20, 1), 0);
}
fn tx(g: &Guest) {
    g.desc(base(1), 0x9000, 72, 0, 0);
    g.post(1, 0);
    g.kick(1);
}
#[test]
fn intx_level_isr_and_disable() {
    let g = Guest::net(Arc::new(Nic::default()));
    setup(&g.d, VERSION_1);
    tx(&g);
    tx(&g);
    g.d.config_write(4, 2, 0x406).unwrap();
    g.d.config_write(4, 2, 6).unwrap();
    assert_eq!(read(&g.d, ISR, 1), 1);
    assert_eq!(read(&g.d, ISR, 1), 0);
    assert_eq!(*g.irq.lines.lock().unwrap(), [true, false, true, false]);
    g.put(avail(1), &1u16.to_le_bytes());
    tx(&g);
    assert_eq!(read(&g.d, ISR, 1), 0);
}
#[test]
fn msix_pending_coalesces_and_routes_queue_and_config_separately() {
    let n = Arc::new(Nic::default());
    let g = Guest::net(n.clone());
    let d = &g.d;
    setup(d, VERSION_1 | 1 << 16);
    write(d, 22, 2, 1);
    write(d, 26, 2, 7);
    assert_eq!(read(d, 26, 2), 65535);
    write(d, 26, 2, 1);
    write(d, 16, 2, 2);
    for i in 1..=2 {
        write(d, TABLE + 16 * i, 8, 0xfee00000);
        write(d, TABLE + 16 * i + 8, 4, 40 + i)
    }
    write(d, TABLE + 28, 4, 1);
    d.config_write(0x42, 2, 0xc000).unwrap();
    tx(&g);
    tx(&g);
    n.up.store(true, SeqCst);
    d.poll().unwrap();
    assert_eq!(read(d, PBA, 8), 6);
    assert!(g.irq.msgs.lock().unwrap().is_empty());
    d.config_write(0x42, 2, 0x8000).unwrap();
    assert_eq!(read(d, PBA, 8), 2);
    write(d, TABLE + 28, 4, 0);
    assert_eq!(read(d, PBA, 8), 0);
    assert_eq!(
        *g.irq.msgs.lock().unwrap(),
        [
            MsiMessage {
                address: 0xfee00000,
                data: 42
            },
            MsiMessage {
                address: 0xfee00000,
                data: 41
            }
        ]
    );
    assert!(g.irq.lines.lock().unwrap().is_empty())
}
#[test]
fn indirect_sg_and_event_idx_wrap() {
    let g = Guest::net(Arc::new(Nic::default()));
    g.start();
    g.desc(base(1), 0x8000, 32, 4, 0);
    g.desc(0x8000, 0x9000, 7, 1, 1);
    g.desc(0x8010, 0xa000, 19, 0, 0);
    g.put(avail(1) + 20, &65535u16.to_le_bytes());
    for _ in 0..8191 {
        for _ in 0..8 {
            g.post(1, 0)
        }
        g.kick(1)
    }
    for _ in 0..7 {
        g.post(1, 0)
    }
    g.kick(1);
    assert_eq!(g.idx(used(1)), 65535);
    assert_eq!(read(&g.d, ISR, 1), 0);
    g.post(1, 0);
    g.kick(1);
    assert_eq!(g.idx(used(1)), 0);
    assert_eq!(read(&g.d, ISR, 1), 1);
    assert!(need_event(65535, 0, 65535));
    assert!(!need_event(0, 0, 65535));
    assert_eq!(g.get(used(1) + 68, 2), [0, 0]);
}
#[test]
fn malicious_chains_stop_at_needs_reset_without_publishing() {
    for case in 0..10 {
        let g = Guest::net(Arc::new(Nic::default()));
        g.start();
        let a = base(1);
        match case {
            0 => g.desc(a, 0x9000, 32, 1, 0),
            1 => g.desc(a, 0x9000, 32, 1, 8),
            2 => {
                g.desc(a, 0x8000, 16, 4, 0);
                g.desc(0x8000, 0x9000, 16, 4, 0)
            }
            3 => g.desc(a, u64::MAX - 8, 64, 0, 0),
            4 => g.desc(a, 0x9000, u32::MAX, 0, 0),
            5 => g.desc(a, 1 << 20, 32, 0, 0),
            6 => g.desc(a, 0x9000, 32, 2, 0),
            7 => g.desc(a, 0x9000, 32, 3, 1),
            8 => g.desc(a, 0x9000, 15, 4, 0),
            _ => g.desc(a, 0x9000, 16, 5, 0),
        }
        g.post(1, 0);
        assert!(g.d.notify(1).is_err(), "{case}");
        assert_eq!(read(&g.d, 20, 1), 79);
        assert_eq!(g.idx(used(1)), 0);
        assert_eq!(read(&g.d, ISR, 1), 3);
        g.d.reset().unwrap();
        assert_eq!(read(&g.d, 20, 1), 0);
    }
}

#[test]
fn untouched_pci_cfg_window_reads_as_zero_during_enumeration() {
    let g = Guest::net(Arc::new(Nic::default()));
    for size in [1, 2, 4] {
        for addr in (0xa4..0xa8).step_by(size as usize) {
            assert_eq!(g.d.config_read(addr, size).unwrap(), 0);
        }
    }
}
