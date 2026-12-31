use super::support::*;

fn input(kind: VirtioInput) -> Guest {
    Guest::new(|m, irq| VirtioPci::input(m, irq, 19, kind))
}
fn select(g: &Guest, selector: u8, sub: u8) -> Vec<u8> {
    write(&g.d, DEVICE, 1, selector.into());
    write(&g.d, DEVICE + 1, 1, sub.into());
    let n = read(&g.d, DEVICE + 2, 1);
    (0..n)
        .map(|i| read(&g.d, DEVICE + 8 + i, 1) as u8)
        .collect()
}
#[test]
fn profiles_selectors_and_pci_cfg() {
    for (kind, slot, product, name, serial) in [
        (
            VirtioInput::Keyboard,
            12,
            1,
            "Reims VirtIO Keyboard",
            "reims-kbd-0",
        ),
        (
            VirtioInput::Tablet,
            13,
            2,
            "Reims VirtIO Tablet",
            "reims-tablet-0",
        ),
    ] {
        let g = input(kind);
        let d = &g.d;
        assert_eq!(d.slot() as u8, slot);
        assert_eq!(d.config_read(2, 2).unwrap(), 0x1052);
        assert_eq!(d.config_read(10, 2).unwrap(), 0x0980);
        assert_eq!(d.config_read(0x90, 4).unwrap(), 136);
        d.config_write(4, 2, 6).unwrap();
        for i in 0..2 {
            write(d, 22, 2, i);
            write(d, 24, 2, 128);
            assert_eq!(read(d, 24, 2), 64);
        }
        assert_eq!(select(&g, 1, 0), name.as_bytes());
        assert_eq!(select(&g, 2, 0), serial.as_bytes());
        assert_eq!(select(&g, 3, 0), [6, 0, 244, 26, product, 0, 1, 0]);
        let keys = select(&g, 17, 1);
        if product == 1 {
            assert_eq!((keys.len(), keys[0], keys[31]), (32, 254, 1));
            assert_eq!(select(&g, 17, 17), [31]);
            assert!(select(&g, 16, 0).is_empty());
            assert!(select(&g, 18, 0).is_empty());
        } else {
            assert_eq!((keys[34], keys[41]), (7, 4));
            assert_eq!(select(&g, 16, 0), [2]);
            assert_eq!(select(&g, 17, 2), [0, 1]);
            assert_eq!(select(&g, 17, 3), [3]);
            for sub in 0..=1 {
                assert_eq!(select(&g, 18, sub), words(&[0, 32767, 0, 0, 0]));
            }
            assert!(select(&g, 18, 2).is_empty());
        }
        assert!(select(&g, 255, 255).is_empty());
        d.config_write(0x9c, 4, DEVICE as u32).unwrap();
        d.config_write(0xa0, 4, 2).unwrap();
        d.config_write(0xa4, 2, 1).unwrap();
        assert_eq!(read(d, DEVICE + 2, 1), name.len() as u64);
    }
}
fn buffers(g: &Guest, start: u16, end: u16) {
    for i in start..end {
        g.desc(
            base(0) + 16 * u64::from(i),
            0x8000 + 8 * u64::from(i),
            8,
            2,
            0,
        );
        g.post(0, i);
    }
}
fn save(g: &Guest) -> Vec<u8> {
    let mut b = vec![];
    g.d.save_to(&mut b).unwrap();
    b
}
#[test]
fn keyboard_overflow_evicts_whole_reports_and_driver_ok_drains() {
    let g = input(VirtioInput::Keyboard);
    let inj = g.d.injector();
    inj.send_key(1, true).unwrap();
    for _ in 0..256 {
        inj.send_key(32, false).unwrap();
    }
    buffers(&g, 0, 3);
    assert_eq!(g.idx(used(0)), 0);
    g.start();
    assert_eq!(g.idx(used(0)), 2);
    assert_eq!(g.get(0x8000, 16), words(&[0x200001, 0, 0, 0]));
    buffers(&g, 3, 4);
    g.kick(0);
    assert_eq!(g.idx(used(0)), 4);
    g.d.reset().unwrap();
    assert_eq!(read(&g.d, 24, 2), 64);
    drop(g);
    assert!(inj.send_key(1, false).is_err());
}
#[test]
fn tablet_reports_are_atomic_and_restore_button_history() {
    let g = input(VirtioInput::Tablet);
    g.start();
    let inj = g.d.injector();
    assert!(inj.send_key(1, true).is_err());
    buffers(&g, 0, 6);
    inj.send_pointer(99999, 3, 7).unwrap();
    assert_eq!(g.idx(used(0)), 0);
    assert_eq!(g.get(0x8000, 48), [0; 48]);
    let bytes = save(&g);
    let h = input(VirtioInput::Tablet);
    h.d.quiesce().unwrap();
    h.d.load_from(1, &mut &bytes[..]).unwrap();
    assert_eq!(save(&h), bytes);
    h.d.resume().unwrap();
    buffers(&h, 0, 7);
    h.kick(0);
    assert_eq!(h.idx(used(0)), 7);
    assert_eq!(
        h.get(0x8000, 56),
        words(&[
            3, 32767, 0x10003, 3, 0x14a0001, 1, 0x1100001, 1, 0x1110001, 1, 0x1120001, 1, 0, 0
        ])
    );
    let inj = h.d.injector();
    inj.send_pointer(1, 2, 7).unwrap();
    inj.send_scroll(-2).unwrap();
    buffers(&h, 0, 5);
    h.kick(0);
    assert_eq!(h.idx(used(0)), 12);
    assert_eq!(
        h.get(0x8000, 40),
        words(&[3, 1, 0x10003, 2, 0, 0, 0x80002, u32::MAX - 1, 0, 0])
    );
}
#[test]
fn led_status_round_trip_and_bad_input_buffers() {
    let g = input(VirtioInput::Keyboard);
    g.start();
    select(&g, 17, 1);
    g.submit(1, &words(&[17, 1, 0x10011, 1, 17, 0]), 0);
    assert_eq!(g.d.input_leds().unwrap(), 2);
    let b = save(&g);
    g.d.quiesce().unwrap();
    assert!(g.d.load_from(1, &mut &b[..b.len() - 1]).is_err());
    g.d.load_from(1, &mut &b[..]).unwrap();
    assert_eq!(save(&g), b);
    g.d.resume().unwrap();
    assert_eq!(read(&g.d, DEVICE, 2), 0x111);
    buffers(&g, 0, 2);
    g.desc(base(0) + 16, 0x8008, 7, 2, 0);
    assert!(g.d.injector().send_key(3, true).is_err());
    assert_eq!(g.idx(used(0)), 0);
    assert_eq!(g.get(0x8000, 16), [0; 16]);
}

struct Entropy(bool);
impl RngBackend for Entropy {
    fn fill(&mut self, bytes: &mut [u8]) -> Res<()> {
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = (i + 1) as u8;
        }
        if self.0 {
            return Err(VmmError::Device("entropy unavailable".into()));
        }
        Ok(())
    }
}
#[test]
fn rng_scatter_empty_config_and_no_partial_publication() {
    for case in 0..4 {
        let g = Guest::new(|m, irq| VirtioPci::rng(m, irq, 19, Entropy(case == 1)));
        let d = &g.d;
        assert_eq!(d.slot() as u8, 14);
        assert_eq!(d.config_read(2, 2).unwrap(), 0x1044);
        assert_eq!(d.config_read(10, 2).unwrap(), 255);
        assert_eq!(d.config_read(0x90, 4).unwrap(), 0);
        d.config_write(4, 2, 6).unwrap();
        assert_eq!(read(d, 24, 2), 64);
        write(d, DEVICE, 4, 123);
        assert_eq!(read(d, DEVICE, 8), 0);
        g.start();
        g.desc(
            base(0),
            0x8000,
            if case == 3 { 0 } else { 64 },
            if case >= 2 { 1 } else { 3 },
            1,
        );
        g.desc(base(0) + 16, 0x9000, 32, 2, 0);
        g.post(0, 0);
        let result = d.notify(0);
        if case == 0 {
            result.unwrap();
            assert_eq!(g.len(0, 0), 96);
            assert_eq!(g.get(0x8000, 64), (1..=64).collect::<Vec<u8>>());
            assert_eq!(g.get(0x9000, 32), (65..=96).collect::<Vec<u8>>());
            let bytes = save(&g);
            d.quiesce().unwrap();
            d.load_from(1, &mut &bytes[..]).unwrap();
            assert_eq!(save(&g), bytes);
        } else {
            assert!(result.is_err());
            assert_eq!(g.idx(used(0)), 0);
            assert_eq!(g.get(0x8000, 64), [0; 64]);
            assert_eq!(read(d, 20, 1), 79);
        }
    }
}
#[test]
fn rng_reentrant_reset_invalidates_scatter() {
    struct Reset(Arc<Mutex<Weak<VirtioPci>>>);
    impl RngBackend for Reset {
        fn fill(&mut self, b: &mut [u8]) -> Res<()> {
            b.fill(1);
            self.0.lock().unwrap().upgrade().unwrap().reset()
        }
    }
    let handle = Arc::new(Mutex::new(Weak::new()));
    let g = Guest::new(|m, irq| VirtioPci::rng(m, irq, 19, Reset(handle.clone())));
    *handle.lock().unwrap() = Arc::downgrade(&g.d);
    g.start();
    buffers(&g, 0, 1);
    g.kick(0);
    assert_eq!(read(&g.d, 20, 1), 0);
    assert_eq!(g.idx(used(0)), 0);
    assert_eq!(g.get(0x8000, 8), [0; 8]);
}
