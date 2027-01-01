use super::support::*;

fn control(f: &Fabric, p: u64, setup: [u8; 8], data: u64) {
    let input = setup[0] & 128 != 0;
    let len = u16::from_le_bytes([setup[6], setup[7]]) as u32;
    let trt = if len == 0 {
        0
    } else if input {
        3
    } else {
        2
    };
    f.trb(p, u64::from_le_bytes(setup), 8, kind(2) | IDT | (trt << 16));
    let mut status = p + 16;
    if len != 0 {
        f.trb(
            p + 16,
            data,
            len,
            kind(3) | ISP | if input { DIR } else { 0 },
        );
        status += 16;
    }
    f.trb(
        status,
        0,
        0,
        kind(4) | IOC | if len == 0 || !input { DIR } else { 0 },
    );
}
#[test]
fn descriptor_control_stages_short_data_and_status() {
    let (h, f) = keyboard();
    control(&f, EP0, [0x80, 6, 0, 1, 0, 0, 64, 0], DATA);
    control(&f, EP0 + 48, [0x80, 6, 0, 2, 0, 0, 34, 0], DATA + 64);
    control(&f, EP0 + 96, [0x81, 6, 0, 0x22, 0, 0, 128, 0], DATA + 128);
    write(&h, DB + 4, 1);
    assert_eq!(f.bytes::<8>(DATA), [18, 1, 0, 2, 0, 0, 0, 64]);
    assert_eq!(f.bytes::<4>(DATA + 8), [0x27, 0x06, 1, 0]);
    assert_eq!(f.dword(EVENTS + 3 * 16 + 8), (13 << 24) | 46);
    assert_eq!(f.qword(EVENTS + 3 * 16), EP0 + 16);
    assert_eq!(f.qword(EVENTS + 4 * 16), EP0 + 32);
    assert_eq!(f.cc(4), 1);
    assert_eq!(f.bytes::<4>(DATA + 64), [9, 2, 34, 0]);
    assert_eq!(f.bytes::<3>(DATA + 78), [3, 1, 1]);
    assert_eq!(f.bytes::<3>(DATA + 91), [7, 5, 0x81]);
    assert_eq!(f.bytes::<6>(DATA + 128), [5, 1, 9, 6, 0xa1, 1]);
    assert_eq!(f.cc(6), 13);
    assert_eq!(f.cc(7), 1);
    assert_eq!(f.qword(OUT + 40), EP0 + 145);
}
#[test]
fn led_out_and_protocol_roundtrip_wait_for_status() {
    let (h, f) = keyboard();
    f.put(DATA, &[0x12]);
    control(&f, EP0, [0x21, 9, 0, 2, 0, 0, 1, 0], DATA);
    f.word(EP0 + 44, 0);
    write(&h, DB + 4, 1);
    assert_eq!(h.leds(8).unwrap(), 0);
    assert_eq!(f.qword(OUT + 40), EP0 + 1);
    f.word(EP0 + 44, kind(4) | IOC | DIR);
    control(&f, EP0 + 48, [0x21, 11, 0, 0, 0, 0, 0, 0], 0);
    control(&f, EP0 + 80, [0xa1, 3, 0, 0, 0, 0, 1, 0], DATA);
    control(&f, EP0 + 128, [0x21, 11, 1, 0, 0, 0, 0, 0], 0);
    control(&f, EP0 + 160, [0xa1, 3, 0, 0, 0, 0, 1, 0], DATA + 1);
    write(&h, DB + 4, 1);
    assert_eq!(h.leds(8).unwrap(), 0x12);
    assert_eq!(f.bytes::<2>(DATA), [0, 1]);
    assert_eq!(f.cc(7), 1);
}
#[test]
fn nak_wake_shift_a_and_release() {
    let (h, f) = keyboard();
    for n in 0..4 {
        f.trb(EP1 + 16 * n, DATA + 8 * n, 8, kind(1) | IOC)
    }
    write(&h, DB + 4, 3);
    assert_eq!(f.event(3), 0);
    assert_eq!(f.qword(OUT + 104), EP1 + 1);
    h.key(8, 0xe1, true).unwrap();
    h.key(8, 4, true).unwrap();
    h.key(8, 4, false).unwrap();
    h.key(8, 0xe1, false).unwrap();
    assert_eq!(f.bytes::<8>(DATA + 8), [2, 0, 4, 0, 0, 0, 0, 0]);
    assert_eq!(f.bytes::<8>(DATA + 16), [2, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(f.bytes::<8>(DATA + 24), [0; 8]);
    for n in 3..7 {
        assert_eq!(f.cc(n), 1)
    }
}
#[test]
fn rollover_recovery_and_idle_timer() {
    let mut keyboard = UsbKeyboard::default();
    for k in 4..=9 {
        keyboard.key(k, true).unwrap()
    }
    assert_eq!(keyboard.report(), [0, 0, 4, 5, 6, 7, 8, 9]);
    keyboard.key(10, true).unwrap();
    assert_eq!(keyboard.report(), [0, 0, 1, 1, 1, 1, 1, 1]);
    keyboard.key(4, false).unwrap();
    assert_eq!(keyboard.report(), [0, 0, 5, 6, 7, 8, 9, 10]);
    let (h, f) = self::keyboard();
    control(&f, EP0, [0x21, 10, 0, 2, 0, 0, 0, 0], 0);
    write(&h, DB + 4, 1);
    f.trb(EP1, DATA, 8, kind(1) | IOC);
    write(&h, DB + 4, 3);
    h.advance_microframes(63).unwrap();
    assert_eq!(f.event(4), 0);
    h.advance_microframes(1).unwrap();
    assert_eq!(f.cc(4), 1);
    assert_eq!(read(&h, 0x1000), 64);
}
#[test]
fn tablet_six_bytes_short_residue_and_isp() {
    for flags in [IOC, ISP, 0] {
        let (h, f) = new();
        h.attach_tablet(8).unwrap();
        enumerate(&h, &f);
        f.put(DATA, &[0xaa; 8]);
        f.trb(EP1, DATA, 8, kind(1) | flags);
        write(&h, DB + 4, 3);
        h.pointer(8, 5, 0x1234, 65535, -2).unwrap();
        assert_eq!(
            f.bytes::<8>(DATA),
            [5, 0x34, 0x12, 255, 127, 254, 0xaa, 0xaa]
        );
        if flags == 0 {
            assert_eq!(f.event(3), 0)
        } else {
            assert_eq!(f.event(3), kind(32) | SLOT | DCI);
            assert_eq!(f.dword(EVENTS + 56), (13 << 24) | 2);
        }
    }
}
#[test]
fn passthrough_nak_cancel_unplug_and_snapshot_refusal() {
    let (h, f) = new();
    let log = Arc::new(Mutex::new(Vec::new()));
    h.attach_backend(
        8,
        Box::new(Mock {
            log: log.clone(),
            speed: UsbSpeed::Full,
            reply: Err(UsbError::Nak),
        }),
    )
    .unwrap();
    assert!(h.check_save_ready().is_err());
    assert!(h.quiesce().is_err());
    enumerate(&h, &f);
    f.trb(EP1, DATA, 8, kind(1) | IOC);
    write(&h, DB + 4, 3);
    h.wake(8).unwrap();
    f.trb(CMD + 48, 0, 0, kind(15) | SLOT | DCI);
    write(&h, DB, 0);
    h.unplug(8).unwrap();
    assert_eq!(
        *log.lock().unwrap(),
        [
            "attach",
            "cancel None",
            "reset",
            "address",
            "in",
            "in",
            "cancel Some(129)",
            "cancel None",
            "unplug"
        ]
    );
    assert!(h.check_save_ready().is_ok());
}
#[test]
fn clear_endpoint_halt_completes_without_stalling_ep0() {
    let (h, f) = keyboard();
    control(&f, EP0, [2, 1, 0, 0, 0x81, 0, 0, 0], 0);
    write(&h, DB + 4, 1);
    assert_eq!(f.cc(3), 1);
    assert_eq!(f.qword(EVENTS + 48), EP0 + 16);
    assert_eq!(f.dword(OUT + 32) & 7, 1);
    let mut t = UsbTablet::default();
    assert_eq!(t.control([2, 1, 0, 0, 0x81, 0, 0, 0], &mut []), Ok(0));
    assert_eq!(
        t.control([2, 1, 0, 0, 0x82, 0, 0, 0], &mut []),
        Err(UsbError::Stall)
    );
}
