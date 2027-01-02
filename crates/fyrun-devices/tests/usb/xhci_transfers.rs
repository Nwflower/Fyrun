use super::support::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const CH: u32 = 16;
const COOKIE: u64 = 0xdead_beef_1234_5678;
const BIG: u64 = 0xc000;
#[derive(Default)]
struct Source {
    ready: AtomicBool,
    calls: AtomicUsize,
    bulk: Mutex<Vec<u8>>,
}
impl Source {
    fn delivered(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
    fn enable(&self) {
        self.ready.store(true, Ordering::SeqCst)
    }
}
struct Adapter(Arc<Source>);
impl UsbDeviceBackend for Adapter {
    fn speed(&self) -> UsbSpeed {
        UsbSpeed::Full
    }
    fn hotplug(&mut self) -> UsbResult<()> {
        Ok(())
    }
    fn reset(&mut self) -> UsbResult<()> {
        Ok(())
    }
    fn cancel(&mut self, _: Option<u8>) -> UsbResult<()> {
        Ok(())
    }
    fn unplug(&mut self) -> UsbResult<()> {
        Ok(())
    }
    fn control(&mut self, s: [u8; 8], _: &mut [u8]) -> UsbResult<usize> {
        assert_eq!(s[1], 5);
        Ok(0)
    }
    fn interrupt(&mut self, ep: u8, data: &mut [u8]) -> UsbResult<usize> {
        assert_eq!(ep, 0x81);
        if !self.0.ready.load(Ordering::SeqCst) {
            return Err(UsbError::Nak);
        }
        let n = self.0.calls.fetch_add(1, Ordering::SeqCst);
        data.fill(n as u8);
        Ok(data.len())
    }
    fn bulk(&mut self, ep: u8, data: &mut [u8]) -> UsbResult<usize> {
        assert_eq!(ep, 1);
        self.0.calls.fetch_add(1, Ordering::SeqCst);
        self.0.bulk.lock().unwrap().extend_from_slice(data);
        Ok(data.len())
    }
    fn isoch(&mut self, ep: u8, data: &mut [u8]) -> UsbResult<usize> {
        assert_eq!(ep, 0x81);
        if self.0.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(UsbError::Transaction);
        }
        data.fill(0x5a);
        Ok(data.len())
    }
}
fn adapter(dci: u32, ty: u32) -> (Arc<XhciController>, Arc<Fabric>, Arc<Source>) {
    let (h, f) = new();
    let source = Arc::new(Source::default());
    h.attach_backend(8, Box::new(Adapter(source.clone())))
        .unwrap();
    write(&h, P8, 16 | CSC);
    reset_p8(&h, &f);
    f.set_address();
    f.trb(CMD, 0, 0, kind(9));
    f.trb(CMD + 16, IN, 0, kind(11) | SLOT);
    write(&h, DB, 0);
    f.word(IN + 4, 1 | (1 << dci));
    f.word(IN + 32, (dci << 27) | (1 << 20));
    let ctx = IN + 32 + 32 * u64::from(dci);
    f.word(ctx + 4, (8 << 16) | (ty << 3));
    f.put(ctx + 8, &(EP1 | 1).to_le_bytes());
    f.trb(CMD + 32, IN, 0, kind(12) | SLOT);
    write(&h, DB, 0);
    assert_eq!(f.cc(2), 1);
    (h, f, source)
}
fn large_ring(h: &XhciController, f: &Fabric) {
    f.trb(TABLE, BIG, 512, 0);
    ptr(h, INTR + 16, TABLE);
    ptr(h, INTR + 24, BIG | 8);
}
#[test]
fn nak_then_300_tds_complete_in_two_wakes() {
    let (h, f, s) = adapter(3, 7);
    large_ring(&h, &f);
    for n in 0..300 {
        f.trb(EP1 + n * 16, 0xa000 + n, 1, kind(1) | IOC);
    }
    write(&h, DB + 4, 3);
    assert_eq!(s.delivered(), 0);
    s.enable();
    h.wake(8).unwrap();
    assert_eq!(s.delivered(), 256);
    assert_eq!(f.qword(OUT + 104), EP1 + 256 * 16 + 1);
    assert_eq!(f.qword(BIG + 256 * 16), 0);
    h.wake(8).unwrap();
    assert_eq!(s.delivered(), 300);
    for n in 0..300 {
        assert_eq!(f.qword(BIG + n * 16), EP1 + n * 16);
        assert_eq!(f.bytes::<1>(0xa000 + n), [n as u8]);
    }
}
#[test]
fn tick_resumes_300_commands_across_snapshot() {
    let (h, f) = new();
    init(&h, &f);
    large_ring(&h, &f);
    ptr(&h, CRCR, 0xa001);
    for n in 0..300 {
        f.trb(0xa000 + n * 16, 0, 0, kind(23));
    }
    write(&h, DB, 0);
    assert_eq!(read(&h, CRCR) & 8, 8);
    assert_eq!(f.qword(BIG + 255 * 16), 0xa000 + 255 * 16);
    assert_eq!(f.qword(BIG + 256 * 16), 0);
    h.quiesce().unwrap();
    let mut data = Vec::new();
    h.save_to(&mut data).unwrap();
    h.load_from(1, &mut data.as_slice()).unwrap();
    h.resume().unwrap();
    h.advance_microframes(1).unwrap();
    for n in 0..300 {
        assert_eq!(f.qword(BIG + n * 16), 0xa000 + n * 16);
        assert_eq!(f.dword(BIG + n * 16 + 12), kind(33));
    }
}
#[test]
fn full_ring_signals_cc21_and_resumes_on_erdp_without_replay() {
    let (h, f, s) = adapter(3, 7);
    s.enable();
    for n in 0..70 {
        f.trb(EP1 + n * 16, DATA + n, 1, kind(1) | IOC);
    }
    write(&h, DB + 4, 3);
    // Three enumeration events + 59 TDs + one host controller error.
    assert_eq!(s.delivered(), 59);
    assert_eq!(f.cc(62), 21);
    assert_eq!(f.event(62), kind(37));
    assert_eq!(f.event(63), 0);
    assert_eq!(read(&h, USBSTS) & 0x1001, 0);
    h.advance_microframes(1).unwrap();
    assert_eq!(s.delivered(), 59);
    write(&h, INTR, 3);
    ptr(&h, INTR + 24, EVENTS + 63 * 16 + 8);
    assert_eq!(s.delivered(), 70);
    for n in 59..70 {
        let index = (n + 4) % 64;
        assert_eq!(f.qword(EVENTS + index * 16), EP1 + n * 16);
        assert_eq!(f.cc(index), 1);
    }
    assert_eq!(f.event(0) & 1, 0);
    assert_eq!(read(&h, USBSTS) & 0x1001, 0);
}
#[test]
fn full_ring_preserves_multi_event_tail_across_save() {
    let (h, f) = keyboard();
    for n in 0..58 {
        f.trb(CMD + 48 + 16 * n, 0, 0, kind(23))
    }
    write(&h, DB, 0);
    h.key(8, 4, true).unwrap();
    f.trb(EP1, DATA, 4, kind(1) | CH | IOC);
    f.trb(EP1 + 16, DATA + 64, 4, kind(1) | IOC);
    write(&h, DB + 4, 3);
    assert_eq!(f.cc(61), 1);
    assert_eq!(f.cc(62), 21);
    h.quiesce().unwrap();
    let mut data = Vec::new();
    h.save_to(&mut data).unwrap();
    h.load_from(1, &mut data.as_slice()).unwrap();
    h.resume().unwrap();
    ptr(&h, INTR + 24, EVENTS + 63 * 16 + 8);
    assert_eq!(f.qword(EVENTS + 63 * 16), EP1 + 16);
    assert_eq!(f.cc(63), 1);
    assert_eq!(f.qword(OUT + 104), EP1 + 33);
}
#[test]
fn chained_out_gathers_immediate_and_dma_once() {
    let (h, f, s) = adapter(2, 2);
    f.put(DATA, &[4, 5, 6]);
    f.trb(EP1, 0x030201, 3, kind(1) | IDT | CH);
    f.trb(EP1 + 16, DATA, 3, kind(1) | IOC);
    write(&h, DB + 4, 2);
    assert_eq!(s.delivered(), 1);
    assert_eq!(*s.bulk.lock().unwrap(), [1, 2, 3, 4, 5, 6]);
    assert_eq!(f.cc(3), 1);
    assert_eq!(f.qword(EVENTS + 48), EP1 + 16);
}
#[test]
fn chained_interrupt_short_is_local_to_second_buffer() {
    let (h, f) = new();
    h.attach_tablet(8).unwrap();
    enumerate(&h, &f);
    h.pointer(8, 1, 0x1234, 0x5678, -1).unwrap();
    f.trb(EP1, DATA, 4, kind(1) | CH | IOC);
    f.trb(EP1 + 16, DATA + 32, 4, kind(1) | ISP);
    f.put(DATA + 32, &[0xee; 4]);
    write(&h, DB + 4, 3);
    assert_eq!(f.bytes::<4>(DATA), [1, 0x34, 0x12, 0x78]);
    assert_eq!(f.bytes::<4>(DATA + 32), [0x56, 255, 0xee, 0xee]);
    assert_eq!(f.dword(EVENTS + 56), 1 << 24);
    assert_eq!(f.qword(EVENTS + 64), EP1 + 16);
    assert_eq!(f.dword(EVENTS + 72), (13 << 24) | 2);
}
#[test]
fn trailing_ioc_reuses_reported_short_residue() {
    let (h, f) = new();
    h.attach_tablet(8).unwrap();
    enumerate(&h, &f);
    h.pointer(8, 1, 23, 42, 0).unwrap();
    f.trb(EP1, DATA, 8, kind(1) | CH | ISP);
    f.trb(EP1 + 16, DATA + 8, 8, kind(1) | IOC);
    write(&h, DB + 4, 3);
    for n in 0..2 {
        let event = EVENTS + (3 + n) * 16;
        assert_eq!(f.qword(event), EP1 + n * 16);
        assert_eq!(f.event(3 + n), kind(32) | DCI | SLOT);
        assert_eq!(f.cc(3 + n), 13);
        assert_eq!(f.dword(event + 8) & 0xffffff, 2);
    }
    assert_eq!(f.event(5), 0);
}
#[test]
fn event_data_without_ioc_preserves_edtla() {
    let (h, f) = keyboard();
    h.key(8, 4, true).unwrap();
    f.trb(EP1, DATA, 8, kind(1) | CH);
    f.trb(EP1 + 16, !COOKIE, 0, kind(7) | CH);
    f.trb(EP1 + 32, COOKIE, 0, kind(7) | IOC);
    write(&h, DB + 4, 3);
    assert_eq!(f.qword(EVENTS + 48), COOKIE);
    assert_eq!(f.event(3), kind(32) | DCI | SLOT | 4);
    assert_eq!(f.cc(3), 1);
    assert_eq!(f.dword(EVENTS + 56) & 0xffffff, 8);
    assert_eq!(f.event(4), 0);
}
#[test]
fn event_data_returns_cookie_and_edtla_for_exact_and_short() {
    for len in [6, 8] {
        let (h, f) = new();
        h.attach_tablet(8).unwrap();
        enumerate(&h, &f);
        h.pointer(8, 1, 23, 42, 0).unwrap();
        f.trb(EP1, DATA, len, kind(1) | CH);
        f.trb(EP1 + 16, COOKIE, 0, kind(7) | IOC);
        write(&h, DB + 4, 3);
        assert_eq!(f.qword(EVENTS + 48), COOKIE);
        assert_eq!(f.event(3), kind(32) | DCI | SLOT | 4);
        assert_eq!(f.dword(EVENTS + 56) & 0xffffff, 6);
        assert_eq!(f.cc(3), if len == 6 { 1 } else { 13 });
        assert_eq!(f.event(4), 0);
    }
}
#[test]
fn isoch_transaction_error_does_not_halt_next_td() {
    let (h, f, s) = adapter(3, 5);
    f.trb(EP1, DATA, 8, kind(5) | IOC);
    f.trb(EP1 + 16, DATA + 8, 8, kind(5) | IOC);
    write(&h, DB + 4, 3);
    assert_eq!(s.delivered(), 2);
    assert_eq!(f.cc(3), 4);
    assert_eq!(f.cc(4), 1);
    assert_eq!(f.bytes::<8>(DATA + 8), [0x5a; 8]);
    assert_eq!(f.dword(OUT + 96) & 7, 1);
    assert_eq!(f.qword(OUT + 104), EP1 + 33);
}
#[test]
fn command_ring_full_keeps_first_unexecuted_command() {
    let (h, f) = new();
    init(&h, &f);
    f.trb(TABLE, EVENTS, 16, 0);
    for n in 0..20 {
        f.trb(CMD + n * 16, 0, 0, kind(9))
    }
    write(&h, DB, 0);
    assert_eq!(f.cc(14), 21);
    assert_eq!(read(&h, CRCR) & 8, 8);
    assert_eq!(read(&h, USBSTS) & 0x1001, 0);
    ptr(&h, INTR + 24, EVENTS + 15 * 16 + 8);
    for n in 14..20 {
        let i = (n + 1) % 16;
        assert_eq!(f.qword(EVENTS + 16 * i), CMD + 16 * n);
        assert_eq!(f.event(i) >> 24, n as u32 + 1);
        assert_eq!(f.cc(i), 1);
    }
}
#[test]
fn partial_chain_does_not_invoke_backend_and_cyclic_chain_is_bounded() {
    let (h, f, s) = adapter(2, 2);
    f.trb(EP1, DATA, 4, kind(1) | CH);
    write(&h, DB + 4, 2);
    assert_eq!(s.delivered(), 0);
    assert_eq!(f.qword(OUT + 72), EP1 + 1);
    f.trb(EP1 + 16, EP1, 0, kind(6));
    write(&h, DB + 4, 2);
    assert_eq!(s.delivered(), 0);
    assert_eq!(f.cc(3), 5);
}
