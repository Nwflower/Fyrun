use super::support::Radio;
use crate::usb_support::*;
use fyrun_devices::wireless::UsbReimsBt;
use std::sync::atomic::Ordering::SeqCst;

fn pair() -> (UsbReimsBt, Arc<Radio>) {
    let b = Arc::new(Radio::default());
    (UsbReimsBt::new(b.clone()), b)
}
fn descriptor(d: &mut UsbReimsBt, kind: u8, id: u8) -> Vec<u8> {
    let mut bytes = vec![0; 255];
    let n = d
        .control([128, 6, id, kind, 0, 0, 255, 0], &mut bytes)
        .unwrap();
    bytes.truncate(n);
    bytes
}
fn alt(d: &mut UsbReimsBt, n: u8) -> UsbResult<usize> {
    d.control([1, 11, n, 0, 1, 0, 0, 0], &mut [])
}
#[test]
fn usb_descriptors_and_all_sco_alternates() {
    let (mut d, _) = pair();
    assert_eq!(d.speed(), UsbSpeed::Full);
    assert_eq!(
        descriptor(&mut d, 1, 0),
        [
            18, 1, 0, 2, 224, 1, 1, 64, 92, 10, 232, 33, 18, 1, 1, 2, 0, 1
        ]
    );
    let c = descriptor(&mut d, 2, 0);
    assert_eq!(c.len(), 177);
    assert_eq!(
        &c[..18],
        &[9, 2, 177, 0, 2, 1, 0, 192, 0, 9, 4, 0, 0, 3, 224, 1, 1, 0]
    );
    assert_eq!(
        &c[18..39],
        &[
            7, 5, 129, 3, 16, 0, 1, 7, 5, 130, 2, 64, 0, 0, 7, 5, 2, 2, 64, 0, 0
        ]
    );
    assert_eq!(descriptor(&mut d, 3, 0), [4, 3, 9, 4]);
    for (id, name) in [(1, "reims-vgpu"), (2, "Bluetooth Adapter")] {
        let s = descriptor(&mut d, 3, id);
        assert_eq!(s.len(), s[0] as usize);
        assert_eq!(
            s[2..].iter().step_by(2).copied().collect::<Vec<_>>(),
            name.as_bytes()
        );
    }
    d.control([0, 9, 1, 0, 0, 0, 0, 0], &mut []).unwrap();
    let mut byte = [0];
    d.control([128, 8, 0, 0, 0, 0, 1, 0], &mut byte).unwrap();
    assert_eq!(byte, [1]);
    for (i, size) in [0, 9, 17, 25, 33, 49].into_iter().enumerate() {
        let at = 39 + i * 23;
        let n = i as u8;
        assert_eq!(
            &c[at..at + 23],
            &[
                9, 4, 1, n, 2, 224, 1, 1, 0, 7, 5, 131, 1, size, 0, 1, 7, 5, 3, 1, size, 0, 1
            ]
        );
        alt(&mut d, n).unwrap();
        d.control([129, 10, 0, 0, 1, 0, 1, 0], &mut byte).unwrap();
        assert_eq!(byte, [n]);
    }
    assert_eq!(alt(&mut d, 6), Err(UsbError::Stall));
    assert_eq!(d.control([2, 1, 0, 0, 130, 0, 0, 0], &mut []), Ok(0));
    assert_eq!(
        d.control([0, 5, 128, 0, 0, 0, 0, 0], &mut []),
        Err(UsbError::Stall)
    );
}
#[test]
fn class_commands_and_stalls() {
    let (mut d, b) = pair();
    for t in [32, 33] {
        for cmd in [0, 224] {
            assert_eq!(
                d.control([t, cmd, 0, 0, 0, 0, 4, 0], &mut [1, 2, 1, 9]),
                Ok(4)
            );
        }
    }
    for (req, n) in [(0, 2), (0, 3), (1, 4)] {
        assert_eq!(
            d.control([32, req, 0, 0, 0, 0, n, 0], &mut [1, 2, 1, 9][..n as usize]),
            Err(UsbError::Stall)
        )
    }
    assert_eq!(*b.sent.lock().unwrap(), vec![vec![1, 1, 2, 1, 9]; 4]);
    assert_eq!(d.bulk(2, &mut vec![0; 65540]), Err(UsbError::Stall));
    assert_eq!(d.isoch(3, &mut [0; 259]), Err(UsbError::Stall));
    assert_eq!(d.interrupt(1, &mut [0; 16]), Err(UsbError::Stall));
    assert_eq!(d.bulk(0x81, &mut [0; 64]), Err(UsbError::Stall))
}
#[test]
fn fragmented_acl_both_directions_and_event_fence() {
    let (mut d, b) = pair();
    for bytes in [&[1, 2, 3][..], &[0, 7], &[8, 9, 1, 2, 0, 0]] {
        assert_eq!(d.bulk(2, &mut bytes.to_vec()), Ok(bytes.len()))
    }
    assert_eq!(
        *b.sent.lock().unwrap(),
        [vec![2, 1, 2, 3, 0, 7, 8, 9], vec![2, 1, 2, 0, 0]]
    );
    let mut buf = [0; 16];
    for byte in [4, 14, 2, 7, 8, 2, 1, 2, 1, 0, 9] {
        b.input.lock().unwrap().push_back(byte);
        assert_eq!(d.bulk(130, &mut buf), Err(UsbError::Nak));
    }
    assert_eq!(d.interrupt(129, &mut buf[..2]), Ok(2));
    assert_eq!(&buf[..2], &[14, 2]);
    assert_eq!(d.bulk(130, &mut buf), Err(UsbError::Nak));
    assert_eq!(d.interrupt(129, &mut buf), Ok(2));
    assert_eq!(&buf[..2], &[7, 8]);
    assert_eq!(d.bulk(130, &mut buf), Ok(5));
    assert_eq!(&buf[..5], &[1, 2, 1, 0, 9]);
    assert_eq!(d.interrupt(129, &mut buf), Err(UsbError::Nak))
}
#[test]
fn sco_alt_flush_and_reset_are_selective() {
    let (mut d, b) = pair();
    alt(&mut d, 1).unwrap();
    d.bulk(2, &mut [1, 2]).unwrap();
    d.isoch(3, &mut [7]).unwrap();
    b.input
        .lock()
        .unwrap()
        .extend([3, 1, 2, 8, 1, 2, 3, 4, 5, 6, 7, 8, 4, 9, 0, 3, 2]);
    let mut buf = [0; 64];
    assert_eq!(d.isoch(131, &mut buf), Ok(9));
    alt(&mut d, 2).unwrap();
    b.input.lock().unwrap().extend([3, 1, 9]);
    assert_eq!(d.isoch(131, &mut buf), Ok(0));
    assert_eq!(d.interrupt(129, &mut buf), Ok(2));
    d.bulk(2, &mut [0, 0]).unwrap();
    d.isoch(3, &mut [2, 3]).unwrap();
    d.isoch(3, &mut [0]).unwrap();
    assert_eq!(
        *b.sent.lock().unwrap(),
        [vec![2, 1, 2, 0, 0], vec![3, 2, 3, 0]]
    );
    b.input.lock().unwrap().extend([4, 1, 0, 2, 1, 2, 0, 0]);
    assert_eq!(d.bulk(130, &mut buf), Err(UsbError::Nak));
    d.reset().unwrap();
    assert_eq!(b.resets.load(SeqCst), 1);
    assert_eq!(d.bulk(130, &mut buf), Err(UsbError::Nak));
    assert_eq!(d.interrupt(129, &mut buf), Err(UsbError::Nak))
}
#[test]
fn bounded_waiting_queue_and_maximum_acl() {
    let (mut d, b) = pair();
    let mut packet = vec![0; 65539];
    packet[..4].copy_from_slice(&[1, 2, 255, 255]);
    assert_eq!(d.bulk(2, &mut packet), Ok(65539));
    assert_eq!(b.sent.lock().unwrap()[0].len(), 65540);
    for _ in 0..3 {
        let mut q = b.input.lock().unwrap();
        q.push_back(2);
        q.extend(&packet)
    }
    assert_eq!(d.interrupt(129, &mut [0; 8]), Err(UsbError::Nak));
    assert!(b.input.lock().unwrap().len() > 65540);
    for _ in 0..3 {
        assert_eq!(d.bulk(130, &mut packet), Ok(65539))
    }
    assert!(b.input.lock().unwrap().is_empty())
}
#[test]
fn repeated_port_reset_reaches_the_bluetooth_backend_once() {
    let (d, b) = pair();
    let (h, f) = new();
    init(&h, &f);
    h.attach_bluetooth(8, d).unwrap();
    write(&h, P8, 16 | CSC);
    h.advance_microframes(399).unwrap();
    // The x86 guest issued a burst of 67 resets before reading descriptors.
    for _ in 1..67 {
        write(&h, P8, 16);
    }
    assert_eq!(b.resets.load(SeqCst), 1);
    assert!(h.check_save_ready().is_err());
    assert!(h.quiesce().is_err());
    h.advance_microframes(1).unwrap();
    assert_eq!(read(&h, P8) & (16 | PRC | 2), PRC | 2);
    h.check_save_ready().unwrap();
    h.quiesce().unwrap();
    h.resume().unwrap();
    write(&h, P8, 16 | PRC);
    assert_eq!(b.resets.load(SeqCst), 2);
}

#[test]
fn real_xhci_enumeration_command_event_and_acl_trbs() {
    let (d, b) = pair();
    let (h, f) = new();
    h.attach_bluetooth(8, d).unwrap();
    write(&h, P8, 16 | CSC);
    reset_p8(&h, &f);
    f.set_address();
    f.trb(CMD, 0, 0, kind(9));
    f.trb(CMD + 16, IN, 0, kind(11) | SLOT);
    write(&h, DB, 0);
    f.word(IN + 4, 1 | 8 | 16 | 32);
    f.word(IN + 32, (5 << 27) | (1 << 20));
    for (n, typ, max, base) in [(3, 7, 16, EP1), (4, 2, 64, 0xa000), (5, 6, 64, 0xb000)] {
        let ctx = IN + 32 + 32 * n;
        f.word(ctx + 4, (max << 16) | (typ << 3));
        f.put(ctx + 8, &(base | 1).to_le_bytes())
    }
    f.trb(CMD + 32, IN, 0, kind(12) | SLOT);
    write(&h, DB, 0);
    assert_eq!(f.cc(2), 1);
    f.trb(
        EP0,
        u64::from_le_bytes([128, 6, 0, 1, 0, 0, 18, 0]),
        8,
        kind(2) | IDT | 3 << 16,
    );
    f.trb(EP0 + 16, DATA, 18, kind(3) | DIR);
    f.trb(EP0 + 32, 0, 0, kind(4) | IOC);
    f.trb(
        EP0 + 48,
        u64::from_le_bytes([0, 9, 1, 0, 0, 0, 0, 0]),
        8,
        kind(2) | IDT,
    );
    f.trb(EP0 + 64, 0, 0, kind(4) | IOC | DIR);
    f.trb(
        EP0 + 80,
        u64::from_le_bytes([32, 224, 0, 0, 0, 0, 3, 0]),
        8,
        kind(2) | IDT | 2 << 16,
    );
    f.trb(EP0 + 96, 0x0c03, 3, kind(3) | IDT);
    f.trb(EP0 + 112, 0, 0, kind(4) | IOC | DIR);
    write(&h, DB + 4, 1);
    assert_eq!(f.dword(DATA + 8), 0x21e80a5c);
    assert_eq!(f.cc(5), 1);
    f.trb(0xa000, 0x00000201, 4, kind(1) | IDT | IOC);
    write(&h, DB + 4, 4);
    assert_eq!(
        *b.sent.lock().unwrap(),
        [vec![1, 3, 12, 0], vec![2, 1, 2, 0, 0]]
    );
    f.trb(EP1, DATA + 32, 4, kind(1) | IOC);
    f.trb(0xb000, DATA + 64, 5, kind(1) | IOC);
    write(&h, DB + 4, 5);
    write(&h, DB + 4, 3);
    assert_eq!(f.cc(7), 0);
    b.input
        .lock()
        .unwrap()
        .extend([4, 14, 2, 3, 12, 2, 1, 2, 1, 0, 9]);
    h.wake(8).unwrap();
    assert_eq!(f.bytes::<4>(DATA + 32), [14, 2, 3, 12]);
    assert_eq!(f.bytes::<5>(DATA + 64), [1, 2, 1, 0, 9]);
    assert_eq!(f.cc(7), 1);
    assert_eq!(f.cc(8), 1);
    h.quiesce().unwrap();
    let mut saved = Vec::new();
    h.save_to(&mut saved).unwrap();
    h.load_from(1, &mut saved.as_slice()).unwrap();
    h.resume().unwrap();
}
