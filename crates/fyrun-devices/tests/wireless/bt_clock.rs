#![deny(unsafe_code)]

use super::support::Radio;
use crate::usb_support::*;
use fyrun_devices::wireless::{UsbReimsBt, WlanBackend, awdl::HeCapabilities};

fn pair() -> (UsbReimsBt, Arc<Radio>) {
    let radio = Arc::new(Radio::default());
    (UsbReimsBt::new(radio.clone()), radio)
}

fn command(d: &mut UsbReimsBt, op: u16, params: &[u8]) -> UsbResult<usize> {
    let mut cmd = op.to_le_bytes().to_vec();
    cmd.push(params.len() as u8);
    cmd.extend_from_slice(params);
    d.control([0x21, 0xe0, 0, 0, 0, 0, cmd.len() as u8, 0], &mut cmd)
}

fn event<const N: usize>(d: &mut UsbReimsBt) -> [u8; N] {
    let mut bytes = [0; N];
    for chunk in bytes.chunks_mut(16) {
        assert_eq!(d.interrupt(0x81, chunk), Ok(chunk.len()));
    }
    bytes
}

fn local(d: &mut UsbReimsBt) -> u32 {
    assert_eq!(command(d, 0x1407, &[0x34, 0x12, 0]), Ok(6));
    let reply = event::<14>(d);
    assert_eq!(reply[..8], [0x0e, 12, 1, 7, 0x14, 0, 0x34, 0x12]);
    assert_eq!(reply[12..], [0, 0]);
    u32::from_le_bytes(reply[8..12].try_into().unwrap())
}

#[test]
fn wireless_clock_status_and_deterministic_ticks() {
    let (mut d, radio) = pair();
    assert_eq!(local(&mut d), 1);
    for (which, status) in [(1, 2), (2, 0x12), (255, 0x12)] {
        assert_eq!(command(&mut d, 0x1407, &[0xcd, 0x0a, which]), Ok(6));
        assert_eq!(
            event::<14>(&mut d),
            [14, 12, 1, 7, 20, status, 0xcd, 0x0a, 0, 0, 0, 0, 0, 0]
        );
    }
    for p in [&[][..], &[1], &[1, 2], &[1, 2, 0, 0]] {
        assert_eq!(command(&mut d, 0x1407, p), Ok(3 + p.len()));
        assert_eq!(event::<14>(&mut d)[5], 0x12);
    }
    for n in 2..=260 {
        assert_eq!(local(&mut d), n);
    }
    assert_eq!(d.interrupt(0x81, &mut [0; 16]), Err(UsbError::Nak));
    assert!(radio.sent.lock().unwrap().is_empty());
    d.reset().unwrap();
    assert_eq!(local(&mut d), 1);
}

#[test]
fn wireless_supported_commands_merge_only_complete_successful_maps() {
    let (mut d, radio) = pair();
    for (status, original) in [(0, 0x00), (0, 0x20), (0, 0x80), (1, 0x40)] {
        assert_eq!(command(&mut d, 0x1002, &[]), Ok(3));
        assert_eq!(radio.sent.lock().unwrap().pop().unwrap(), [1, 2, 16, 0]);
        let mut reply = [0x55; 70];
        reply[..6].copy_from_slice(&[14, 68, 3, 2, 16, status]);
        reply[6 + 15] = original;
        radio.input.lock().unwrap().push_back(4);
        radio.input.lock().unwrap().extend(&reply[..21]);
        assert_eq!(d.interrupt(0x81, &mut [0; 16]), Err(UsbError::Nak));
        radio.input.lock().unwrap().extend(&reply[21..]);
        if status == 0 {
            reply[6 + 15] |= 0x80;
        }
        assert_eq!(event::<70>(&mut d), reply);
    }
    // Short command complete and LMP/LE feature pages remain byte-exact.
    for (lo, hi, len) in [(2, 16, 4), (3, 16, 12), (4, 16, 14), (3, 32, 12)] {
        let mut reply = vec![14, len, 2, lo, hi, 0];
        reply.resize(2 + usize::from(len), 0x4c);
        radio.input.lock().unwrap().extend([4]);
        radio.input.lock().unwrap().extend(&reply);
        let mut buf = [0; 16];
        assert_eq!(d.interrupt(0x81, &mut buf), Ok(reply.len()));
        assert_eq!(buf[..reply.len()], reply);
    }
}

fn snapshot(d: &dyn VmStateCodec) -> Vec<u8> {
    let mut bytes = Vec::new();
    d.save_to(&mut bytes).unwrap();
    bytes
}

#[test]
fn wireless_snapshot_resumes_partial_event_before_acl_and_next_tick() {
    let (mut d, radio) = pair();
    d.quiesce().unwrap();
    let legacy = snapshot(&d);
    assert_eq!(legacy.len(), 12 + 20 + 12 + 12 + 5);
    d.resume().unwrap();
    assert_eq!(local(&mut d), 1);
    command(&mut d, 0x1407, &[0, 0, 0]).unwrap();
    radio.input.lock().unwrap().extend([2, 1, 0, 1, 0, 9]);
    assert_eq!(event::<8>(&mut d), [14, 12, 1, 7, 20, 0, 0, 0]);
    d.quiesce().unwrap();
    let saved = snapshot(&d);
    assert_eq!(command(&mut d, 0x1407, &[0; 3]), Err(UsbError::Nak));
    let (mut restored, _) = pair();
    restored.quiesce().unwrap();
    restored.load_from(1, &mut saved.as_slice()).unwrap();
    assert_eq!(snapshot(&restored), saved);
    restored.resume().unwrap();
    let mut acl = [0; 5];
    assert_eq!(restored.bulk(0x82, &mut acl), Err(UsbError::Nak));
    assert_eq!(event::<6>(&mut restored), [2, 0, 0, 0, 0, 0]);
    assert_eq!(restored.bulk(0x82, &mut acl), Ok(5));
    assert_eq!(acl, [1, 0, 1, 0, 9]);
    assert_eq!(local(&mut restored), 3);
    restored.quiesce().unwrap();
    restored.load_from(1, &mut legacy.as_slice()).unwrap();
    assert_eq!(snapshot(&restored), legacy);
    restored.resume().unwrap();
    assert_eq!(local(&mut restored), 1);
}

fn reseal(image: &mut [u8]) {
    let (mut a, mut b) = (1u32, 0u32);
    for byte in &image[12..] {
        a = (a + u32::from(*byte)) % 65521;
        b = (b + a) % 65521;
    }
    image[8..12].copy_from_slice(&((b << 16) | a).to_le_bytes());
}

#[test]
fn wireless_clock_wrap_and_transactional_rejection() {
    let (mut d, radio) = pair();
    assert_eq!(local(&mut d), 1);
    d.quiesce().unwrap();
    let original = snapshot(&d);
    let tail = original.len() - 4;
    assert_eq!(&original[tail - 4..tail], b"CLK1");
    for invalid in [0u32, 2, 1 << 28, u32::MAX] {
        let mut bad = original.clone();
        bad[tail..].copy_from_slice(&invalid.to_le_bytes());
        reseal(&mut bad);
        assert!(d.load_from(1, &mut bad.as_slice()).is_err());
        assert_eq!(snapshot(&d), original);
    }
    assert_eq!(radio.loads.load(std::sync::atomic::Ordering::SeqCst), 0);
    let mut near_wrap = original;
    let n = (1u32 << 28) - 2;
    for at in [16, 24] {
        near_wrap[at..at + 8].copy_from_slice(&u64::from(n).to_le_bytes());
    }
    near_wrap[tail..].copy_from_slice(&n.to_le_bytes());
    reseal(&mut near_wrap);
    d.load_from(1, &mut near_wrap.as_slice()).unwrap();
    d.resume().unwrap();
    assert_eq!(local(&mut d), 0x0fff_ffff);
    assert_eq!(local(&mut d), 0);
    assert_eq!(local(&mut d), 1);
}

#[test]
fn wireless_queue_backpressure_does_not_consume_a_tick() {
    let (mut d, _) = pair();
    let capacity = 128 * 1024 / 14;
    for _ in 0..capacity {
        assert_eq!(command(&mut d, 0x1407, &[0; 3]), Ok(6));
    }
    assert_eq!(command(&mut d, 0x1407, &[0; 3]), Err(UsbError::Nak));
    for n in 1..=capacity {
        let e = event::<14>(&mut d);
        assert_eq!(e[8..12], (n as u32).to_le_bytes());
    }
    assert_eq!(local(&mut d), capacity as u32 + 1);
}

#[test]
fn wireless_le_parameters_clamp_overlap_and_complete_errors_locally() {
    let (mut d, radio) = pair();
    let mut p = [0; 15];
    p[2..4].copy_from_slice(&u16::MAX.to_le_bytes());
    p[13] = 7;
    assert_eq!(command(&mut d, 0x2006, &p), Ok(18));
    let sent = radio.sent.lock().unwrap().pop().unwrap();
    assert_eq!(&sent[..8], &[1, 6, 32, 15, 32, 0, 0, 64]);
    assert_eq!(sent[8..], p[4..]);
    p[4] = 1;
    p[14] = 255;
    assert_eq!(command(&mut d, 0x2006, &p), Ok(18));
    assert_eq!(radio.sent.lock().unwrap().pop().unwrap()[4..], p);
    assert_eq!(d.interrupt(0x81, &mut [0; 16]), Err(UsbError::Nak));
    p[4] = 0;
    p[14] = 0;
    p[..4].copy_from_slice(&[32, 0, 64, 0]);
    for (at, value, status) in [
        (0, 65, 0x12),
        (4, 5, 0x12),
        (5, 4, 0x12),
        (13, 0, 0x12),
        (13, 8, 0x12),
        (14, 4, 0x12),
        (2, 31, 0x11),
    ] {
        let mut bad = p;
        if status == 0x11 {
            bad[0] = 1;
        }
        bad[at] = value;
        assert_eq!(command(&mut d, 0x2006, &bad), Ok(18));
        assert_eq!(event::<6>(&mut d), [14, 4, 1, 6, 32, status]);
    }
    assert_eq!(command(&mut d, 0x2006, &p[..14]), Ok(17));
    assert_eq!(event::<6>(&mut d), [14, 4, 1, 6, 32, 0x12]);
    assert!(radio.sent.lock().unwrap().is_empty());
    assert_eq!(local(&mut d), 1);
}

#[test]
fn wireless_xhci_retries_waiting_interrupt_after_local_command() {
    let (d, radio) = pair();
    let (h, f) = new();
    h.attach_bluetooth(8, d).unwrap();
    enumerate(&h, &f);
    f.trb(EP1, DATA, 14, kind(1) | IOC);
    write(&h, DB + 4, 3);
    assert_eq!(f.cc(3), 0);
    f.trb(
        EP0,
        u64::from_le_bytes([32, 0, 0, 0, 0, 0, 6, 0]),
        8,
        kind(2) | IDT | 2 << 16,
    );
    f.trb(EP0 + 16, 0x0000_0000_0003_1407, 6, kind(3) | IDT);
    f.trb(EP0 + 32, 0, 0, kind(4) | IOC | DIR);
    write(&h, DB + 4, 1);
    h.quiesce().unwrap();
    let image = snapshot(h.as_ref());
    h.load_from(1, &mut image.as_slice()).unwrap();
    h.resume().unwrap();
    h.advance_microframes(1).unwrap();
    assert_eq!(f.cc(3), 1);
    assert_eq!(f.cc(4), 1);
    assert_eq!(
        f.bytes::<14>(DATA),
        [14, 12, 1, 7, 20, 0, 0, 0, 1, 0, 0, 0, 0, 0]
    );
    assert!(radio.sent.lock().unwrap().is_empty());
}

#[test]
fn wireless_awdl_he_is_optional_and_length_checked() {
    let radio = Radio::default();
    assert!(radio.awdl_capabilities().is_some());
    assert_eq!(radio.awdl_he_capabilities(), None);
    let mut body = vec![0; 21];
    assert_eq!(HeCapabilities::from_body(&body).unwrap().body(), body);
    body[6] = 0x18;
    assert!(HeCapabilities::from_body(&body).is_err());
    body.extend([0; 8]);
    assert!(HeCapabilities::from_body(&body).is_ok());
    body[12] = 0x80;
    body.extend([0x19, 0, 0]); // Two streams, two RUs, 31 bits in total.
    assert!(HeCapabilities::from_body(&body).is_err());
    body.push(0);
    assert_eq!(HeCapabilities::from_body(&body).unwrap().body(), body);
    body.push(0);
    assert!(HeCapabilities::from_body(&body).is_err());
}
