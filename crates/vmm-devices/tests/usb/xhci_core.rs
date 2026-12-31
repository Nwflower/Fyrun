use super::support::*;

#[test]
fn pci_identity_sizing_caps_and_decode() {
    let (h, _) = new();
    assert_eq!(h.device_kind(), "xhci");
    assert_eq!(XhciPciConfig::ADDRESS.device, 5);
    assert_eq!(h.config_read(0, 4).unwrap(), 0x000d_1b36);
    assert_eq!(h.config_read(8, 4).unwrap(), 0x0c03_3001);
    assert_eq!(h.config_read(0x34, 1).unwrap(), 0x90);
    assert_eq!(h.config_read(0x90, 4).unwrap(), 0x000f_a011);
    assert_eq!(h.config_read(0x94, 4).unwrap(), 0x3000);
    assert_eq!(h.config_read(0x98, 4).unwrap(), 0x3800);
    h.config_write(16, 4, u32::MAX).unwrap();
    h.config_write(20, 4, u32::MAX).unwrap();
    assert_eq!(h.config_read(16, 4).unwrap(), 0xffff_c004);
    assert_eq!(h.config_read(20, 4).unwrap(), u32::MAX);
    h.config_write(16, 4, 0x8123_4567).unwrap();
    h.config_write(20, 4, 1).unwrap();
    assert_eq!(h.pci_config().unwrap().bar0_gpa(), 0x1_8123_4000);
    assert_eq!(read(&h, 0), 0x0100_0040);
    assert_eq!(read(&h, 4), 0x0e00_1040);
    assert_eq!(read(&h, 0x28), 0x708);
    assert_eq!(read(&h, 0x38), 0x701);
    assert_eq!(h.mmio_read(2, &mut [0; 4]), Bus::Fault);
    assert_eq!(h.mmio_read(u64::MAX, &mut [0; 8]), Bus::Unmapped);
    h.config_write(4, 2, 0).unwrap();
    assert_eq!(h.mmio_read(0, &mut [0; 4]), Bus::Unmapped);
}

#[test]
fn init_hotplug_port_reset_and_hcrst() {
    let (h, f) = new();
    assert_eq!(read(&h, USBSTS), 1);
    init(&h, &f);
    assert_eq!(read(&h, INTR + 16) as u64, TABLE);
    assert_eq!(read(&h, USBSTS), 0);
    h.attach_keyboard(8).unwrap();
    assert_eq!(read(&h, P8) & (CSC | 3), CSC | 1);
    assert_eq!(f.qword(EVENTS), 8 << 24);
    assert_eq!(f.event(0), kind(34));
    assert_eq!(read(&h, USBSTS) & 24, 24);
    write(&h, P8, CSC | 16);
    assert_eq!(read(&h, P8) & (PRC | CSC | 3), PRC | 3);
    assert_eq!(f.event(1), kind(34));
    write(&h, P8, PRC);
    write(&h, USBSTS, 24);
    assert_eq!(read(&h, P8) & PRC, 0);
    assert_eq!(read(&h, USBSTS) & 24, 0);
    write(&h, USBCMD, 2);
    assert_eq!(read(&h, USBSTS), 1);
    assert_eq!(read(&h, CONFIG), 0);
    assert_eq!(read(&h, INTR + 16), 0);
    assert_eq!(read(&h, P8) & 1, 1);
    h.unplug(8).unwrap();
    assert_eq!(read(&h, P8) & (CSC | 3), CSC);
}
#[test]
fn superspeed_warm_reset_and_connector_exclusion() {
    let (h, _) = new();
    h.attach_backend(
        1,
        Box::new(Mock {
            log: Arc::default(),
            speed: UsbSpeed::Super,
            reply: Ok(0),
        }),
    )
    .unwrap();
    assert!(h.attach_tablet(8).is_err());
    assert_eq!(read(&h, PORTSC) & 3, 3);
    write(&h, PORTSC, CSC | (1 << 31));
    assert_eq!(read(&h, PORTSC) & (WRC | PRC | CSC), WRC | PRC);
    write(&h, PORTSC, WRC | PRC);
    assert_eq!(read(&h, PORTSC) & (WRC | PRC), 0);
}

#[test]
fn intx_ehb_and_ip_w1c() {
    let (h, f) = new();
    init(&h, &f);
    f.trb(CMD, 0, 0, kind(23));
    write(&h, DB, 0);
    assert_eq!(read(&h, INTR), 3);
    assert_eq!(read(&h, INTR + 24) & 8, 8);
    write(&h, INTR, 3);
    assert_eq!(read(&h, INTR), 2);
    f.trb(CMD + 16, 0, 0, kind(23));
    write(&h, DB, 0);
    assert_eq!(*f.gsi.lock().unwrap(), [true, false]);
    ptr(&h, INTR + 24, EVENTS + 16 + 8);
    assert_eq!(*f.gsi.lock().unwrap(), [true, false, true]);
    write(&h, INTR, 3);
    ptr(&h, INTR + 24, EVENTS + 32 + 8);
    assert_eq!(read(&h, INTR + 24) & 8, 0);
}
#[test]
fn msix_masked_pba_and_secondary_interrupter() {
    let (h, f) = keyboard();
    write(&h, INTR, 3);
    h.config_write(0x92, 2, 0x8000).unwrap();
    let i = INTR + 15 * 32;
    f.trb(TABLE + 64, 0xa000, 16, 0);
    write(&h, i + 8, 1);
    ptr(&h, i + 16, TABLE + 64);
    ptr(&h, i + 24, 0xa000);
    write(&h, i, 2);
    ptr(&h, 0x30f0, 0xfee0_1000);
    write(&h, 0x30f8, 0x52);
    f.trb(EP1, DATA, 8 | (15 << 22), kind(1) | IOC);
    h.key(8, 4, true).unwrap();
    write(&h, DB + 4, 3);
    assert_eq!(read(&h, 0x3800), 1 << 15);
    assert!(f.msi.lock().unwrap().is_empty());
    write(&h, 0x30fc, 0);
    assert_eq!(read(&h, 0x3800), 0);
    assert_eq!(
        *f.msi.lock().unwrap(),
        [MsiMessage {
            address: 0xfee0_1000,
            data: 0x52
        }]
    );
    assert_eq!(f.dword(0xa00c), kind(32) | DCI | SLOT);
    assert_eq!(read(&h, i), 2);
}
#[test]
fn command_link_toggle_and_event_wrap() {
    let (h, f) = new();
    init(&h, &f);
    f.trb(TABLE, EVENTS, 16, 0);
    for n in 0..14 {
        f.trb(CMD + n * 16, 0, 0, kind(23))
    }
    f.trb(CMD + 240, CMD, 0, kind(6) | 2);
    write(&h, DB, 0);
    // Leave one usable entry for Event Ring Full and acknowledge before wrap.
    ptr(&h, INTR + 24, EVENTS + 224 + 8);
    f.trb(CMD + 224, 0, 0, kind(23));
    write(&h, DB, 0);
    for n in 0..15 {
        assert_eq!(f.qword(EVENTS + n * 16), CMD + n * 16);
        assert_eq!(f.event(n), kind(33));
    }
    write(&h, INTR, 3);
    ptr(&h, INTR + 24, EVENTS + 240 + 8);
    for n in 0..2 {
        f.trb(CMD + n * 16, 0, 0, 23 << 10)
    }
    write(&h, DB, 0);
    assert_eq!(f.event(15), kind(33));
    assert_eq!(f.event(0), 33 << 10);
    assert_eq!(f.qword(EVENTS), CMD + 16);
}
#[test]
fn slot_bsr_address_evaluate_and_disable() {
    let (h, f) = new();
    h.attach_keyboard(8).unwrap();
    write(&h, P8, 16);
    init(&h, &f);
    write(&h, CONFIG, 1);
    f.set_address();
    f.trb(CMD, 0, 0, kind(9));
    f.trb(CMD + 16, 0, 0, kind(9));
    f.trb(CMD + 32, IN, 0, kind(11) | SLOT | 512);
    write(&h, DB, 0);
    assert_eq!(f.event(0), kind(33) | SLOT);
    assert_eq!(f.cc(1), 9);
    assert_eq!(f.dword(OUT + 12), 1 << 27);
    f.trb(CMD + 48, IN, 0, kind(11) | SLOT);
    write(&h, DB, 0);
    assert_eq!(f.dword(OUT + 12), (2 << 27) | 1);
    f.word(IN + 36, 123);
    f.word(IN + 68, 32 << 16);
    f.trb(CMD + 64, IN, 0, kind(13) | SLOT);
    f.trb(CMD + 80, 0, 0, kind(10) | SLOT);
    f.trb(CMD + 96, 0, 0, kind(10) | SLOT);
    write(&h, DB, 0);
    assert_eq!(f.dword(OUT + 36) >> 16, 32);
    assert_eq!(f.dword(OUT + 4), (8 << 16) | 123);
    assert_eq!(f.cc(5), 1);
    assert_eq!(f.cc(6), 11);
}
#[test]
fn endpoint_stop_move_restart_and_device_reset() {
    let (h, f) = keyboard();
    assert_eq!(f.dword(OUT + 12) >> 27, 3);
    f.trb(CMD + 48, 0, 0, kind(15) | SLOT | DCI);
    f.trb(CMD + 64, EP1 + 65, 0, kind(16) | SLOT | DCI);
    write(&h, DB, 0);
    assert_eq!(f.dword(OUT + 96) & 7, 3);
    assert_eq!(f.qword(OUT + 104), EP1 + 65);
    f.trb(EP1 + 64, 0, 0, kind(8) | IOC);
    write(&h, DB + 4, 3);
    assert_eq!(f.event(5), kind(32) | SLOT | DCI);
    assert_eq!(f.dword(OUT + 96) & 7, 1);
    f.trb(CMD + 80, 0, 0, kind(17) | SLOT);
    write(&h, DB, 0);
    assert_eq!(f.dword(OUT + 12), 1 << 27);
    assert_eq!(f.dword(OUT + 96), 0);
}
#[test]
fn linux_s3_restore_requests_reinitialization() {
    let (h, f) = new();
    init(&h, &f);
    assert_eq!(h.config_read(0x60, 1).unwrap(), 0x30);
    write(&h, USBCMD, 0);
    write(&h, USBCMD, 1 << 8);
    assert_eq!(read(&h, USBSTS), 1);
    write(&h, USBCMD, 1 << 9);
    assert_eq!(read(&h, USBSTS), 0x401);
    assert_eq!(read(&h, USBCMD), 0);
    write(&h, USBCMD, 1 << 8);
    assert_eq!(read(&h, USBSTS), 1);
    write(&h, USBCMD, 1 << 9);
    write(&h, USBSTS, 1 << 10);
    assert_eq!(read(&h, USBSTS), 1);
    write(&h, USBCMD, 2);
    init(&h, &f);
    f.trb(CMD, 0, 0, kind(23));
    write(&h, DB, 0);
    assert_eq!(f.cc(0), 1);
}
#[test]
fn u3_to_u0_sets_plc_and_posts_port_change() {
    let (h, f) = keyboard();
    write(&h, P8, (1 << 16) | (3 << 5));
    assert_eq!(read(&h, P8) & 0x1e0, 3 << 5);
    write(&h, P8, 1 << 16);
    assert_eq!(read(&h, P8) & (PLC | 0x1e0), PLC);
    assert_eq!(f.event(3), kind(34));
    assert_eq!(f.qword(EVENTS + 48), 8 << 24);
    write(&h, P8, PLC);
    assert_eq!(read(&h, P8) & PLC, 0);
}
#[test]
fn stop_endpoint_reports_the_pending_nak_first() {
    let (h, f) = keyboard();
    f.trb(EP1, DATA, 8, kind(1));
    write(&h, DB + 4, 3);
    h.quiesce().unwrap();
    let mut bytes = Vec::new();
    h.save_to(&mut bytes).unwrap();
    h.load_from(1, &mut bytes.as_slice()).unwrap();
    h.resume().unwrap();
    f.trb(CMD + 48, 0, 0, kind(15) | SLOT | DCI);
    write(&h, DB, 0);
    assert_eq!(f.event(3), kind(32) | SLOT | DCI);
    assert_eq!(f.cc(3), 26);
    assert_eq!(f.qword(EVENTS + 48), EP1);
    assert_eq!(f.event(4), kind(33) | SLOT);
    assert_eq!(f.cc(4), 1);
    assert_eq!(f.dword(OUT + 96) & 7, 3);
}
