use vmm_contracts::{BusAccessResult::*, IoPortHandler, VmStateCodec};
use vmm_devices::pc::smc::{AppleSmc, Osk};

fn smc() -> AppleSmc {
    AppleSmc::new(Osk::new(std::array::from_fn(|i| 0xc0 + i as u8)))
}
fn out(s: &AppleSmc, port: u16, value: u8) {
    assert_eq!(s.io_write(port, &[value]), Handled);
}
fn get(s: &AppleSmc, port: u16) -> u8 {
    let mut b = [0];
    assert_eq!(s.io_read(port, &mut b), Handled);
    b[0]
}
fn status(s: &AppleSmc, st: u8, err: u8) {
    assert_eq!((get(s, 4), get(s, 0x1e)), (st, err));
    out(s, 0x1e, 0);
    assert_eq!(get(s, 0x1e), err);
}
fn request(s: &AppleSmc, key: &[u8; 4]) {
    out(s, 4, 0x10);
    assert_eq!(get(s, 4), 12);
    for &b in key {
        out(s, 0, b);
        assert_eq!(get(s, 4), 4);
    }
    out(s, 0, 0xff);
}
fn receive(s: &AppleSmc, want: &[u8]) {
    for &b in want {
        status(s, 5, 0);
        assert_eq!(get(s, 0), b);
    }
    status(s, 0, 0);
    assert_eq!(get(s, 0), want[want.len() - 1]);
}
#[test]
fn six_keys_and_error_latch() {
    let s = smc();
    for (key, data) in [
        (b"MSSD", &[3][..]),
        (b"MSSP", &[0]),
        (b"NATJ", &[0]),
        (b"REV ", &[1, 19, 15, 0, 0, 3]),
    ] {
        request(&s, key);
        receive(&s, data);
    }
    request(&s, b"OSK0");
    receive(&s, &(0xc0..=0xdf).collect::<Vec<_>>());
    request(&s, b"OSK1");
    receive(&s, &(0xe0..=0xff).collect::<Vec<_>>());
    for key in [b"#KEY", b"CLKH", b"NONE"] {
        request(&s, key);
        status(&s, 0, 0x84);
        assert_eq!(get(&s, 0), 0xff);
    }
    for offset in 0..32 {
        if !matches!(offset, 0 | 4 | 30) {
            assert_eq!(s.io_read(offset, &mut [0]), Unmapped);
            assert_eq!(s.io_write(offset, &[1]), Unmapped);
        }
    }
}
#[test]
fn enumeration_stops_before_osk() {
    let s = smc();
    for idx in [0u32, 1, 2, 3, 4, 5, 256, u32::MAX] {
        out(&s, 4, 0x12);
        for b in idx.to_be_bytes() {
            out(&s, 0, b);
        }
        if idx < 4 {
            receive(&s, [b"MSSD", b"MSSP", b"NATJ", b"REV "][idx as usize]);
        } else {
            status(&s, 0, 0xb8);
        }
    }
}
#[test]
fn bad_and_interrupted_commands_keep_valid_history() {
    let s = smc();
    out(&s, 0, 0);
    status(&s, 0, 0x81);
    out(&s, 4, 0x11);
    status(&s, 8, 0x82);
    assert_eq!(get(&s, 0), 0);
    status(&s, 0, 0x81);
    request(&s, b"REV ");
    assert_eq!(get(&s, 0), 1);
    out(&s, 4, 0x12);
    status(&s, 8, 0x80);
    assert_eq!(get(&s, 0), 1);
    out(&s, 4, 0x13);
    status(&s, 8, 0x82);
    for &b in b"MSSD!" {
        out(&s, 0, b);
    }
    receive(&s, &[3]);
    out(&s, 4, 0x12);
    out(&s, 0, 0);
    out(&s, 4, 0x10);
    status(&s, 8, 0x80);
    out(&s, 4, 0x10);
    status(&s, 12, 0x80);
    assert_eq!(get(&s, 0), 3);
}
fn snapshot(s: &AppleSmc) -> Vec<u8> {
    s.quiesce().unwrap();
    let mut bytes = Vec::new();
    s.save_to(&mut bytes).unwrap();
    assert_eq!(s.io_write(4, &[16]), Fault);
    s.resume().unwrap();
    bytes
}
fn restore(s: &AppleSmc, bytes: &[u8]) {
    s.quiesce().unwrap();
    s.load_from(1, &mut &bytes[..]).unwrap();
    s.resume().unwrap();
}
#[test]
fn restore_mid_key_and_mid_response_reinjects_secret_and_last_byte() {
    let s = smc();
    out(&s, 4, 16);
    out(&s, 0, b'O');
    out(&s, 0, b'S');
    let next = smc();
    restore(&next, &snapshot(&s));
    for b in [b'K', b'1', 0] {
        out(&next, 0, b);
    }
    assert_eq!(get(&next, 0), 0xe0);
    let bytes = snapshot(&next);
    assert!(bytes.iter().all(|&x| x < 0xc0));
    let changed = AppleSmc::new(Osk::new([0xac; 64]));
    restore(&changed, &bytes);
    receive(&changed, &[0xac; 31]);
    out(&changed, 4, 16);
    let after = snapshot(&changed);
    assert!(!after.contains(&0xac));
    restore(&s, &after);
    assert_eq!(get(&s, 0), 0xff);
}
#[test]
fn truncated_and_invalid_state_do_not_replace_pending_response() {
    let s = smc();
    request(&s, b"REV ");
    let mut bytes = snapshot(&s);
    s.quiesce().unwrap();
    for n in 0..bytes.len() {
        assert!(s.load_from(1, &mut &bytes[..n]).is_err());
    }
    bytes[4] = 32;
    assert!(s.load_from(1, &mut &bytes[..]).is_err());
    assert!(s.load_from(2, &mut &bytes[..]).is_err());
    s.resume().unwrap();
    receive(&s, &[1, 19, 15, 0, 0, 3]);
}
