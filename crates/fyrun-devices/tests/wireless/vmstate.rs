use super::harness::*;
use super::support::Radio;
use crate::usb_support::{self, VmStateCodec};
use fyrun_devices::{
    usb::{UsbDeviceBackend, UsbError},
    wireless::*,
};
use fyrun_types::{BusAccessResult, MmioHandler};
use std::sync::{Arc, atomic::Ordering::SeqCst};

fn save(d: &dyn VmStateCodec) -> Vec<u8> {
    let mut bytes = Vec::new();
    d.save_to(&mut bytes).unwrap();
    bytes
}
fn seal(bytes: &mut [u8]) {
    let (mut a, mut b) = (1u32, 0u32);
    for &v in &bytes[12..] {
        a = (a + u32::from(v)) % 65521;
        b = (b + a) % 65521
    }
    bytes[8..12].copy_from_slice(&((b << 16) | a).to_le_bytes())
}
fn reject(d: &dyn VmStateCodec, mut bad: &[u8]) {
    let before = save(d);
    assert!(d.load_from(1, &mut bad).is_err());
    assert_eq!(before, save(d))
}
fn verify(d: &dyn VmStateCodec, b: &Radio) {
    assert_eq!(d.state_version(), 1);
    d.check_save_ready().unwrap();
    d.quiesce().unwrap();
    b.state.store(4, SeqCst);
    let bytes = save(d);
    assert_eq!(bytes, save(d));
    b.state.store(7, SeqCst);
    for n in [0, 1, 4, 8, 12, bytes.len() / 2, bytes.len() - 1] {
        reject(d, &bytes[..n])
    }
    let mut bad = bytes.clone();
    bad.push(0);
    reject(d, &bad);
    let mut bad = bytes.clone();
    bad[12] ^= 1;
    reject(d, &bad);
    let mut bad = bytes.clone();
    *bad.last_mut().unwrap() = 255;
    seal(&mut bad);
    reject(d, &bad);
    assert!(d.load_from(2, &mut bytes.as_slice()).is_err());
    assert_eq!(b.state.load(SeqCst), 7);
    assert_eq!(b.loads.load(SeqCst), 0);
    d.load_from(1, &mut bytes.as_slice()).unwrap();
    assert_eq!(b.state.load(SeqCst), 4);
    assert_eq!(b.loads.load(SeqCst), 1);
    assert_eq!(save(d), bytes);
    d.resume().unwrap()
}
#[test]
fn live_wlan_reuses_saved_gpas_and_indices() {
    let r = Rig::new();
    r.describe(DELTA);
    r.write(64, (CFG + DELTA) as u32);
    r.write(72, 1);
    r.word(TX + 136, 14);
    r.word(TX, 1);
    r.write(28, 1);
    assert_eq!(r.read(16), 1);
    r.word(CFG, 0);
    r.put(TX + 144, &u64::MAX.to_le_bytes());
    assert_eq!(r.d.device_kind(), "reims-wlan");
    assert_eq!(r.d.instance_id(), "00:1c.0");
    verify(&r.d, &r.b);
    r.word(TX + 152, 14);
    r.word(TX, 2);
    r.write(32, 1);
    assert_eq!(r.read(16), 1);
    assert_eq!(r.get(TX + 64), 2);
    assert_eq!(r.b.sent.lock().unwrap().len(), 2);
    r.d.quiesce().unwrap();
    assert_eq!(
        r.d.mmio_write(28, &0u32.to_le_bytes()),
        BusAccessResult::Fault
    );
    assert!(r.d.wake(Side::Wifi).is_err());
    let mut bad = save(&r.d);
    bad[62..64].copy_from_slice(&0xffffu16.to_le_bytes());
    seal(&mut bad);
    reject(&r.d, &bad);
    r.d.resume().unwrap()
}
#[test]
fn active_ring_wraps_from_max_and_publishes_wake() {
    let r = Rig::new();
    r.write(28, 1);
    assert_eq!(r.read(16), 1);
    r.d.quiesce().unwrap();
    let mut bytes = save(&r.d);
    // Envelope + MAC/feature/caps + PCI + driver/link + side + first descriptor.
    let at = 12 + 7 + 42 + 25 + 5 + 12 + 16;
    bytes[at..at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    seal(&mut bytes);
    r.word(TX + 64, u32::MAX);
    r.word(TX + 4, u32::MAX);
    r.word(TX + 136 + 15 * 16, 14);
    r.word(TX, 0);
    r.d.load_from(1, &mut bytes.as_slice()).unwrap();
    r.d.resume().unwrap();
    assert_eq!(r.read(16), 1);
    assert_eq!(r.get(TX + 64), 0);
    assert_eq!(r.get(TX + 68), 0);
    assert_eq!(r.read(0x1800), 1);
    assert_eq!(r.b.sent.lock().unwrap().len(), 1)
}
#[test]
fn bt_preserves_partial_h4_streams_and_acl_barrier() {
    let b = Arc::new(Radio::default());
    let mut d = UsbReimsBt::new(b.clone());
    b.input
        .lock()
        .unwrap()
        .extend([4, 14, 1, 5, 2, 1, 2, 0, 0, 4, 7]);
    d.bulk(2, &mut [7, 8, 1]).unwrap();
    assert_eq!(d.interrupt(129, &mut [0]), Ok(1));
    verify(&d, &b);
    let mut data = [0; 8];
    assert_eq!(d.bulk(130, &mut data), Err(UsbError::Nak));
    assert_eq!(d.interrupt(129, &mut data), Ok(2));
    assert_eq!(&data[..2], &[1, 5]);
    assert_eq!(d.bulk(130, &mut data), Ok(4));
    assert_eq!(&data[..4], &[1, 2, 0, 0]);
    b.input.lock().unwrap().push_back(0);
    assert_eq!(d.interrupt(129, &mut data), Ok(2));
    assert_eq!(&data[..2], &[7, 0]);
    d.bulk(2, &mut [0, 9]).unwrap();
    assert_eq!(*b.sent.lock().unwrap(), [vec![2, 7, 8, 1, 0, 9]]);
    d.quiesce().unwrap();
    for (index, value) in [(12, 128), (13, 2), (14, 6), (15, 2), (24, 99)] {
        let mut bad = save(&d);
        bad[index] = value;
        seal(&mut bad);
        reject(&d, &bad)
    }
    d.resume().unwrap()
}
#[test]
fn xhci_validates_all_ports_before_committing_any_adapter() {
    let (h, _) = usb_support::new();
    let a = Arc::new(Radio::default());
    let b = Arc::new(Radio::default());
    h.attach_bluetooth(8, UsbReimsBt::new(a.clone())).unwrap();
    h.attach_bluetooth(9, UsbReimsBt::new(b.clone())).unwrap();
    b.fail.store(true, SeqCst);
    assert!(h.quiesce().is_err());
    assert!(!a.frozen.load(SeqCst));
    b.fail.store(false, SeqCst);
    h.quiesce().unwrap();
    let bytes = save(h.as_ref());
    let positions: Vec<_> = bytes
        .windows(4)
        .enumerate()
        .filter_map(|(i, w)| (w == b"RBT1").then_some(i))
        .collect();
    assert_eq!(positions.len(), 2);
    let p = positions[1];
    let mut bad = bytes.clone();
    bad[p + 14] = 7;
    let n = u32::from_le_bytes(bad[p + 4..p + 8].try_into().unwrap()) as usize;
    seal(&mut bad[p..p + 12 + n]);
    seal(&mut bad);
    reject(h.as_ref(), &bad);
    assert_eq!(a.loads.load(SeqCst), 0);
    assert_eq!(b.loads.load(SeqCst), 0);
    reject(h.as_ref(), &bytes[..bytes.len() - 1]);
    h.load_from(1, &mut bytes.as_slice()).unwrap();
    assert_eq!(bytes, save(h.as_ref()));
    assert_eq!(a.loads.load(SeqCst), 1);
    assert_eq!(b.loads.load(SeqCst), 1);
    h.resume().unwrap();
    assert!(!b.frozen.load(SeqCst));
    assert!(!a.frozen.load(SeqCst))
}
