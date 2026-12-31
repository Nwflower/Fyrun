use super::support::*;

#[test]
fn cyclic_links_are_bounded_on_both_consumers() {
    let (h, f) = new();
    init(&h, &f);
    f.trb(CMD, CMD + 16, 0, kind(6));
    f.trb(CMD + 16, CMD, 0, kind(6));
    write(&h, DB, 0);
    assert_eq!(f.cc(0), 5);
    assert_eq!(read(&h, CRCR) & 8, 0);
    let (h, f) = keyboard();
    f.trb(EP1, EP1, 0, kind(6));
    write(&h, DB + 4, 3);
    assert_eq!(f.cc(3), 5);
    assert_eq!(f.dword(OUT + 96) & 7, 2);
}
#[test]
fn bad_command_gpa_dcbaa_overflow_and_unaligned_context() {
    let (h, f) = new();
    init(&h, &f);
    ptr(&h, CRCR, u64::MAX);
    write(&h, DB, 0);
    assert_eq!(f.cc(0), 2);
    ptr(&h, CRCR, CMD | 1);
    ptr(&h, DCBAAP, u64::MAX);
    f.set_address();
    f.trb(CMD, 0, 0, kind(9));
    f.trb(CMD + 16, IN, 0, kind(11) | SLOT);
    f.trb(CMD + 32, IN + 1, 0, kind(11) | SLOT);
    f.trb(CMD + 48, 0, 0, kind(63));
    write(&h, DB, 0);
    assert_eq!(f.cc(2), 2);
    assert_eq!(f.cc(3), 5);
    assert_eq!(f.cc(4), 5);
    assert_eq!(f.dword(OUT + 12), 0);
}
#[test]
fn erst_faults_halt_until_reset() {
    for (table, base, size) in [
        (0x10000, EVENTS, 16),
        (TABLE, EVENTS, 15),
        (TABLE, EVENTS + 16, 16),
        (TABLE, 0x10000, 16),
        (TABLE, !63u64, 16),
    ] {
        let (h, f) = new();
        init(&h, &f);
        ptr(&h, INTR + 16, table);
        f.trb(TABLE, base, size, 0);
        ptr(&h, INTR + 24, base);
        f.trb(CMD, 0, 0, kind(23));
        assert_eq!(h.mmio_write(DB, &[0; 4]), Bus::Fault);
        assert_eq!(read(&h, USBSTS) & 0x1001, 0x1001);
        assert_eq!(h.mmio_write(USBCMD, &1u32.to_le_bytes()), Bus::Fault);
        write(&h, USBCMD, 2);
        assert_eq!(read(&h, USBSTS), 1);
    }
}
#[test]
fn missing_idt_invalid_target_and_bad_transfer_buffer() {
    let (h, f) = keyboard();
    f.trb(EP0, 0, 8, kind(2));
    write(&h, DB + 4, 1);
    assert_eq!(f.cc(3), 5);
    f.trb(EP1, DATA, 8 | (16 << 22), kind(1));
    write(&h, DB + 4, 3);
    assert_eq!(f.cc(4), 5);
    let (h, f) = keyboard();
    f.trb(EP1, u64::MAX - 3, 8, kind(1));
    write(&h, DB + 4, 3);
    assert_eq!(f.cc(3), 2);
}
#[test]
fn babble_stall_transaction_halt_and_endpoint_reset() {
    for (result, cc) in [
        (Ok(9), 3),
        (Err(UsbError::Stall), 6),
        (Err(UsbError::Transaction), 4),
    ] {
        let (h, f) = new();
        h.attach_backend(
            8,
            Box::new(Mock {
                log: Arc::default(),
                speed: UsbSpeed::Full,
                reply: result,
            }),
        )
        .unwrap();
        enumerate(&h, &f);
        f.trb(EP1, DATA, 8, kind(1));
        write(&h, DB + 4, 3);
        assert_eq!(f.cc(3), cc);
        assert_eq!(f.dword(OUT + 96) & 7, 2);
        assert_eq!(f.qword(OUT + 104), EP1 + 1);
        f.trb(CMD + 48, 0, 0, kind(14) | SLOT | DCI);
        write(&h, DB, 0);
        assert_eq!(f.cc(4), 1);
        assert_eq!(f.dword(OUT + 96) & 7, 3);
    }
}
#[test]
fn memory_and_irq_callbacks_reenter_register_reads() {
    let (h, f) = new();
    init(&h, &f);
    let r = h.clone();
    *f.on_read.lock().unwrap() = Some(Box::new(move || {
        assert_eq!(read(&r, USBCMD), 5);
        assert!(r.quiesce().is_err());
    }));
    let r = h.clone();
    *f.on_irq.lock().unwrap() = Some(Box::new(move || {
        assert_eq!(read(&r, INTR), 3);
        assert_eq!(r.config_read(0, 2).unwrap(), 0x1b36);
    }));
    f.trb(CMD, 0, 0, kind(23));
    write(&h, DB, 0);
    assert!(f.on_irq.lock().unwrap().is_none());
    assert_eq!(f.cc(0), 1);
}
#[test]
fn racing_reset_during_dma_cancels_completion() {
    let (h, f) = new();
    init(&h, &f);
    let (entered, ready) = std::sync::mpsc::channel();
    let (release, wait) = std::sync::mpsc::channel();
    *f.on_read.lock().unwrap() = Some(Box::new(move || {
        entered.send(()).unwrap();
        wait.recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
    }));
    f.trb(CMD, 0, 0, kind(9));
    let worker = h.clone();
    let join = std::thread::spawn(move || worker.mmio_write(DB, &[0; 4]));
    ready
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    write(&h, USBCMD, 2);
    assert_ne!(read(&h, USBSTS) & 0x800, 0);
    release.send(()).unwrap();
    assert_eq!(join.join().unwrap(), Bus::Fault);
    assert_eq!(read(&h, CONFIG), 0);
    assert_eq!(read(&h, USBSTS), 1);
    assert_eq!(f.event(0), 0);
}
fn save(h: &XhciController) -> Vec<u8> {
    let mut v = Vec::new();
    h.save_to(&mut v).unwrap();
    v
}
#[test]
fn deterministic_snapshot_restores_queued_reports_and_ring_cursors() {
    let (h, f) = keyboard();
    h.attach_tablet(9).unwrap();
    h.pointer(9, 1, 20, 30, 2).unwrap();
    h.key(8, 0xe1, true).unwrap();
    h.key(8, 4, true).unwrap();
    assert!(h.save_to(&mut Vec::new()).is_err());
    h.quiesce().unwrap();
    let bytes = save(&h);
    assert_eq!(save(&h), bytes);
    assert!(h.key(8, 4, false).is_err());
    let restored = XhciController::new(f.clone(), f.clone(), 21);
    restored.quiesce().unwrap();
    restored.load_from(1, &mut bytes.as_slice()).unwrap();
    assert_eq!(save(&restored), bytes);
    restored.resume().unwrap();
    f.trb(EP1, DATA, 8, kind(1) | IOC);
    f.trb(EP1 + 16, DATA + 8, 8, kind(1) | IOC);
    write(&restored, DB + 4, 3);
    assert_eq!(f.bytes::<8>(DATA + 8), [2, 0, 4, 0, 0, 0, 0, 0]);
    assert_eq!(f.cc(4), 1);
    assert_eq!(f.cc(5), 1);
    f.trb(CMD + 48, 0, 0, kind(23));
    write(&restored, DB, 0);
    assert_eq!(f.qword(EVENTS + 96), CMD + 48);
}
#[test]
fn all_truncations_bad_version_and_corruption_are_atomic() {
    let (h, _) = keyboard();
    h.quiesce().unwrap();
    let mut bytes = save(&h);
    let (target, _) = new();
    target.quiesce().unwrap();
    let original = save(&target);
    for n in 0..bytes.len() {
        assert!(target.load_from(1, &mut &bytes[..n]).is_err(), "prefix {n}");
    }
    assert!(target.load_from(2, &mut bytes.as_slice()).is_err());
    let mut trailing = bytes.clone();
    trailing.push(0);
    assert!(target.load_from(1, &mut trailing.as_slice()).is_err());
    bytes[12] ^= 1;
    assert!(target.load_from(1, &mut bytes.as_slice()).is_err());
    bytes[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(target.load_from(1, &mut bytes.as_slice()).is_err());
    assert_eq!(save(&target), original);
}
