#![deny(unsafe_code)]

use super::support::*;
use crate::wireless_support::Radio;
use fyrun_devices::wireless::UsbReimsBt;

const ERDP: u64 = INTR + 24;
const SEGMENTS: [(u64, u32); 3] = [(EVENTS, 16), (0xd000, 17), (0xa000, 19)];
const CH: u32 = 16;

fn ring() -> (Arc<XhciController>, Arc<Fabric>) {
    let (h, f) = new();
    init(&h, &f);
    assert_eq!(read(&h, 8) >> 4 & 15, 4);
    for (n, (addr, count)) in SEGMENTS.into_iter().enumerate() {
        f.trb(TABLE + n as u64 * 16, addr, count, 0);
    }
    write(&h, INTR + 8, 3);
    (h, f)
}
fn event(n: u64) -> u64 {
    match n % 52 {
        i @ 0..16 => EVENTS + 16 * i,
        i @ 16..33 => 0xd000 + 16 * (i - 16),
        i => 0xa000 + 16 * (i - 33),
    }
}
fn commands(h: &XhciController, f: &Fabric, range: std::ops::Range<u64>) {
    for n in range {
        f.trb(CMD + 16 * n, 0, 0, kind(23));
    }
    write(h, DB, 0);
}
fn completed(f: &Fabric, n: u64, cmd: u64) {
    let addr = event(n);
    assert_eq!(f.qword(addr), CMD + 16 * cmd, "event {n}");
    assert_eq!(f.dword(addr + 8), 1 << 24);
    assert_eq!(f.dword(addr + 12), (33 << 10) | (1 ^ ((n / 52) as u32 & 1)));
}
fn snapshot(h: &XhciController) -> Vec<u8> {
    let mut bytes = Vec::new();
    h.save_to(&mut bytes).unwrap();
    bytes
}
fn restore(h: &XhciController, f: &Arc<Fabric>) -> XhciController {
    h.quiesce().unwrap();
    let bytes = snapshot(h);
    let next = XhciController::new(f.clone(), f.clone(), 21);
    next.quiesce().unwrap();
    next.load_from(1, &mut bytes.as_slice()).unwrap();
    assert_eq!(snapshot(&next), bytes);
    next.resume().unwrap();
    next
}

#[test]
fn segment_order_erdp_ehb_and_two_wraps() {
    let (h, f) = ring();
    for (start, end, desi) in [
        (0, 16, 1),
        (16, 33, 2),
        (33, 52, 0),
        (52, 89, 2),
        (89, 106, 0),
    ] {
        commands(&h, &f, start..end);
        for n in start..end {
            completed(&f, n, n);
        }
        write(&h, INTR, 3);
        ptr(&h, ERDP, event(end) | 8 | desi);
        assert_eq!(read(&h, ERDP) as u64, event(end) | desi);
        assert_eq!(read(&h, INTR), 2);
    }
    for (base, count) in SEGMENTS {
        assert_eq!(f.bytes::<16>(base + 16 * u64::from(count)), [0; 16]);
    }
}

#[test]
fn ring_full_across_boundary_survives_snapshot_and_resumes_in_order() {
    let (h, f) = ring();
    commands(&h, &f, 0..16);
    ptr(&h, ERDP, event(16) | 9);
    commands(&h, &f, 16..70);
    for n in 16..66 {
        completed(&f, n, n);
    }
    assert_eq!(f.dword(event(66) + 8), 21 << 24);
    assert_eq!(f.dword(event(66) + 12), 37 << 10);
    completed(&f, 15, 15);
    completed(&f, 16, 16);
    let h = restore(&h, &f);
    h.advance_microframes(100).unwrap();
    completed(&f, 15, 15);
    ptr(&h, ERDP, event(33) | 10);
    for n in 66..70 {
        completed(&f, n + 1, n);
    }
    assert_eq!(read(&h, USBSTS) & 0x1001, 0);
}

#[test]
fn cached_segments_and_mid_segment_cursor_survive_restore() {
    let (h, f) = ring();
    commands(&h, &f, 0..22);
    ptr(&h, ERDP, event(22) | 9);
    f.trb(TABLE + 32, 0, 0, 0);
    let h = restore(&h, &f);
    commands(&h, &f, 22..55);
    for n in 22..55 {
        completed(&f, n, n);
    }
    let h = restore(&h, &f);
    commands(&h, &f, 55..56);
    completed(&f, 55, 55);
}

#[test]
fn live_growth_and_shrink_preserve_cursor_and_pcs() {
    let (h, f) = ring();
    write(&h, INTR + 8, 1);
    commands(&h, &f, 0..10);
    write(&h, INTR + 8, 3);
    commands(&h, &f, 10..35);
    ptr(&h, ERDP, event(35) | 10);
    write(&h, INTR + 8, 2);
    let h = restore(&h, &f);
    commands(&h, &f, 35..55);
    for n in 3..55 {
        completed(&f, n, n);
    }
    ptr(&h, ERDP, event(55) | 8);
    commands(&h, &f, 55..83);
    ptr(&h, ERDP, event(83) | 9);
    commands(&h, &f, 83..86);
    assert_eq!(f.qword(EVENTS), CMD + 85 * 16);
    assert_eq!(f.event(0), kind(33));
}

#[test]
fn invalid_last_entry_faults_before_first_event() {
    for (base, size, flags) in [
        (0, 16, 0),
        (0xa000, 0, 0),
        (0xa000, 15, 0),
        (0xa000, 4097, 0),
        (0xa000, 0x10010, 0),
        (0xa000, 16, 1),
        (0xa010, 16, 0),
        (0xffc0, 16, 0),
        (!63, 16, 0),
        (EVENTS + 64, 16, 0),
        (TABLE, 16, 0),
    ] {
        let (h, f) = ring();
        f.trb(TABLE + 32, base, size, flags);
        fault_before_post(&h, &f);
    }
}
fn fault_before_post(h: &XhciController, f: &Fabric) {
    f.trb(CMD, 0, 0, kind(9));
    assert_eq!(h.mmio_write(DB, &[0; 4]), Bus::Fault);
    assert_eq!(read(h, USBSTS) & 0x1001, 0x1001);
    assert_eq!(f.bytes::<16>(EVENTS), [0; 16]);
}
#[test]
fn bounded_table_and_consumer_validation() {
    for size in [0, 17, 65535] {
        let (h, f) = ring();
        write(&h, INTR + 8, size);
        fault_before_post(&h, &f);
    }
    let (h, f) = ring();
    write(&h, INTR + 8, 5);
    ptr(&h, INTR + 16, !63);
    fault_before_post(&h, &f);
    let (h, f) = ring();
    ptr(&h, ERDP, 0xd000 + 17 * 16 + 1);
    fault_before_post(&h, &f);
}

#[test]
fn malformed_snapshot_with_valid_checksum_is_atomic() {
    let (h, f) = ring();
    commands(&h, &f, 0..18);
    h.quiesce().unwrap();
    let original = snapshot(&h);
    let offset = original.windows(4).position(|s| s == b"ERST").unwrap() + 6;
    for (pos, value) in [(offset, 17), (offset + 1, 1), (offset + 1 + 12 + 8, 18)] {
        let mut bytes = original.clone();
        bytes[pos] = value;
        let (mut a, mut b) = (1u32, 0u32);
        for v in &bytes[12..] {
            a = (a + u32::from(*v)) % 65521;
            b = (b + a) % 65521;
        }
        bytes[8..12].copy_from_slice(&(b << 16 | a).to_le_bytes());
        assert!(h.load_from(1, &mut bytes.as_slice()).is_err());
        assert_eq!(snapshot(&h), original);
    }
}

#[derive(Default)]
struct Calls {
    scratch: Option<usize>,
    polls: usize,
    bulk: usize,
}
impl Calls {
    fn check(&mut self, bytes: &[u8]) {
        let ptr = bytes.as_ptr() as usize;
        assert_eq!(*self.scratch.get_or_insert(ptr), ptr);
    }
}
struct Adapter(Arc<Mutex<Calls>>);
impl UsbDeviceBackend for Adapter {
    fn speed(&self) -> UsbSpeed {
        UsbSpeed::Full
    }
    fn hotplug(&mut self) -> UsbResult<()> {
        Ok(())
    }
    fn unplug(&mut self) -> UsbResult<()> {
        Ok(())
    }
    fn reset(&mut self) -> UsbResult<()> {
        Ok(())
    }
    fn cancel(&mut self, _: Option<u8>) -> UsbResult<()> {
        Ok(())
    }
    fn control(&mut self, setup: [u8; 8], _: &mut [u8]) -> UsbResult<usize> {
        assert_eq!(setup[1], 5);
        Ok(0)
    }
    fn bulk(&mut self, ep: u8, bytes: &mut [u8]) -> UsbResult<usize> {
        assert_eq!(ep, 2);
        assert_eq!(bytes, [1, 2, 3, 4, 5, 6, 7, 8]);
        let mut calls = self.0.lock().unwrap();
        calls.check(bytes);
        calls.bulk += 1;
        Ok(bytes.len())
    }
    fn interrupt(&mut self, ep: u8, bytes: &mut [u8]) -> UsbResult<usize> {
        assert_eq!(ep, 0x81);
        let mut calls = self.0.lock().unwrap();
        calls.check(bytes);
        calls.polls += 1;
        assert_eq!(bytes, [0; 8]);
        bytes.fill(0xcc);
        if calls.polls < 3 {
            return Err(UsbError::Nak);
        }
        bytes[..5].copy_from_slice(&[1, 3, 5, 7, 9]);
        Ok(5)
    }
    fn isoch(&mut self, _: u8, _: &mut [u8]) -> UsbResult<usize> {
        Err(UsbError::Stall)
    }
}

#[test]
fn host_retries_once_per_tick_reuses_scratch_and_scatters_short_input() {
    let (h, f) = new();
    let calls = Arc::new(Mutex::new(Calls::default()));
    h.attach_backend(8, Box::new(Adapter(calls.clone())))
        .unwrap();
    enumerate(&h, &f);
    f.word(IN + 4, 17);
    f.word(IN + 32, (4 << 27) | (1 << 20));
    f.word(IN + 164, (64 << 16) | (2 << 3));
    f.put(IN + 168, &0xb001u64.to_le_bytes());
    f.trb(CMD + 48, IN, 0, kind(12) | SLOT);
    write(&h, DB, 0);
    assert_eq!(f.cc(3), 1);

    f.put(DATA, &[0xee; 16]);
    f.trb(EP1, DATA, 3, kind(1) | CH);
    f.trb(EP1 + 16, DATA + 10, 5, kind(1) | IOC);
    write(&h, DB + 4, 3);
    assert_eq!(f.qword(OUT + 104), EP1 + 1);
    assert_eq!(f.cc(4), 0);
    h.advance_microframes(0).unwrap();
    assert_eq!(calls.lock().unwrap().polls, 1);
    h.advance_microframes(u32::MAX).unwrap();
    assert_eq!(calls.lock().unwrap().polls, 2);
    assert_eq!(f.bytes::<16>(DATA), [0xee; 16]);

    f.put(DATA + 64, &[1, 2, 3]);
    f.put(DATA + 96, &[6, 7, 8]);
    f.trb(0xb000, DATA + 64, 3, kind(1) | CH);
    f.trb(0xb010, 0x0504, 2, kind(1) | CH | IDT);
    f.trb(0xb020, DATA + 96, 3, kind(1) | IOC);
    write(&h, DB + 4, 4);
    assert_eq!(calls.lock().unwrap().bulk, 1);
    assert_eq!(f.cc(4), 1);
    h.advance_microframes(1).unwrap();
    assert_eq!(f.bytes::<4>(DATA), [1, 3, 5, 0xee]);
    assert_eq!(f.bytes::<5>(DATA + 10), [7, 9, 0xee, 0xee, 0xee]);
    assert_eq!(f.qword(OUT + 104), EP1 + 33);
    assert_eq!(f.dword(EVENTS + 5 * 16 + 8), (13 << 24) | 3);
    h.advance_microframes(100).unwrap();
    assert_eq!(calls.lock().unwrap().polls, 3);
    assert_eq!(f.cc(6), 0);
}

#[test]
fn bluetooth_pending_interrupt_survives_snapshot_and_completes_on_tick() {
    let (h, f) = new();
    let radio = Arc::new(Radio::default());
    h.attach_bluetooth(8, UsbReimsBt::new(radio.clone()))
        .unwrap();
    enumerate(&h, &f);
    f.trb(EP1, DATA, 2, kind(1) | CH);
    f.trb(EP1 + 16, DATA + 32, 2, kind(1) | IOC);
    write(&h, DB + 4, 3);
    h.advance_microframes(1).unwrap();
    assert_eq!(f.cc(3), 0);
    h.quiesce().unwrap();
    let image = snapshot(&h);
    h.load_from(1, &mut image.as_slice()).unwrap();
    assert_eq!(snapshot(&h), image);
    h.resume().unwrap();
    radio.input.lock().unwrap().extend([4, 14, 2, 3, 12]);
    h.advance_microframes(8).unwrap();
    assert_eq!(f.bytes::<2>(DATA), [14, 2]);
    assert_eq!(f.bytes::<2>(DATA + 32), [3, 12]);
    assert_eq!(f.cc(3), 1);
    assert_eq!(f.qword(OUT + 104), EP1 + 33);
    h.advance_microframes(8).unwrap();
    assert_eq!(f.cc(4), 0);
}

#[test]
fn oversized_td_rejected_before_backend_or_data_dma() {
    for (count, length) in [(17, 65536), (257, 1)] {
        let (h, f) = new();
        let calls = Arc::new(Mutex::new(Calls::default()));
        h.attach_backend(8, Box::new(Adapter(calls.clone())))
            .unwrap();
        enumerate(&h, &f);
        for n in 0..count {
            f.trb(
                EP1 + 16 * n,
                0x10000,
                length,
                kind(1) | if n + 1 == count { IOC } else { CH },
            );
        }
        write(&h, DB + 4, 3);
        assert_eq!(f.cc(3), 5);
        assert_eq!(calls.lock().unwrap().polls, 0);
        assert_eq!(f.dword(OUT + 96) & 7, 2);
    }
}

// Map only the second segment above 4 GiB. Other addresses retain their GPA.
struct HighRam(Arc<Fabric>);
impl GuestMemory for HighRam {
    fn ram_size(&self) -> u64 {
        self.0.ram_size()
    }
    fn read_gpa(&self, p: Gpa, bytes: &mut [u8]) -> Result<(), VmmError> {
        self.0.read_gpa(low(p), bytes)
    }
    fn write_gpa(&self, p: Gpa, bytes: &[u8]) -> Result<(), VmmError> {
        self.0.write_gpa(low(p), bytes)
    }
    fn load_u16_atomic(&self, p: Gpa) -> Result<u16, VmmError> {
        self.0.load_u16_atomic(low(p))
    }
    fn store_u16_atomic(&self, p: Gpa, v: u16) -> Result<(), VmmError> {
        self.0.store_u16_atomic(low(p), v)
    }
    fn pin_range(&self, p: Gpa, size: usize) -> Result<PinnedGuestSlice, VmmError> {
        self.0.pin_range(low(p), size)
    }
}
fn low(p: Gpa) -> Gpa {
    match p.0 {
        0x1_0000_d000..0x1_0000_d110 => Gpa(p.0 - (1 << 32)),
        0xd000..0xd110 => Gpa(0x10000),
        _ => p,
    }
}

#[test]
fn split_erdp_across_4gib_does_not_resume_on_a_torn_pointer() {
    let (_, f) = new();
    let h = XhciController::new(Arc::new(HighRam(f.clone())), f.clone(), 21);
    h.config_write(4, 2, 6).unwrap();
    init(&h, &f);
    f.trb(TABLE, EVENTS, 16, 0);
    f.trb(TABLE + 16, 0x1_0000_d000, 17, 0);
    write(&h, INTR + 8, 2);
    commands(&h, &f, 0..34);
    assert_eq!(f.dword(event(31) + 8), 21 << 24);
    write(&h, ERDP, 0xd009);
    assert_eq!(f.qword(event(32)), 0);
    h.quiesce().unwrap();
    let image = snapshot(&h);
    h.load_from(1, &mut image.as_slice()).unwrap();
    assert_eq!(snapshot(&h), image);
    h.resume().unwrap();
    write(&h, ERDP + 4, 1);
    assert_eq!(f.qword(event(32)), CMD + 31 * 16);
    assert_eq!(f.qword(EVENTS), CMD + 32 * 16);
    assert_eq!(f.event(0), 33 << 10);
    write(&h, INTR, 3);
    ptr(&h, ERDP, EVENTS + 32 + 8);
    assert_eq!(read(&h, ERDP) as u64, EVENTS + 32);
    assert_eq!(read(&h, INTR), 2);
    assert_eq!(read(&h, USBSTS) & 0x1001, 0);
}

#[test]
fn secondary_ring_accepts_sixteen_segments_and_truncated_desi() {
    let (h, f) = keyboard();
    let i = INTR + 15 * 32;
    for n in 0..16 {
        f.trb(TABLE + 64 + n * 16, 0xb000 + n * 256, 16, 0);
    }
    write(&h, i + 8, 16);
    ptr(&h, i + 16, TABLE + 64);
    ptr(&h, i + 24, 0xb000);
    for n in 0..245 {
        f.trb(EP1 + n * 16, 0, 15 << 22, kind(8) | IOC);
    }
    write(&h, DB + 4, 3);
    assert_eq!(f.qword(0xbf40), EP1 + 244 * 16);
    ptr(&h, i + 24, 0xbf50 | 7 | 8);
    assert_eq!(read(&h, i + 24), 0xbf57);
    let h = restore(&h, &f);
    for n in 245..257 {
        f.trb(EP1 + n * 16, 0, 15 << 22, kind(8) | IOC);
    }
    write(&h, DB + 4, 3);
    assert_eq!(f.qword(0xb000), EP1 + 256 * 16);
    assert_eq!(f.dword(0xb00c), (32 << 10) | SLOT | DCI);
    assert_eq!(f.event(3), 0);
}

#[test]
fn blocked_scatter_tail_is_posted_after_restore_without_backend_replay() {
    let (h, f) = keyboard();
    for (n, (addr, count)) in SEGMENTS.into_iter().enumerate() {
        f.trb(TABLE + n as u64 * 16, addr, count, 0);
    }
    ptr(&h, INTR + 16, TABLE);
    write(&h, INTR + 8, 3);
    commands(&h, &f, 3..52);
    h.key(8, 4, true).unwrap();
    f.trb(EP1, DATA, 4, kind(1) | CH | IOC);
    f.trb(EP1 + 16, DATA + 32, 4, kind(1) | IOC);
    write(&h, DB + 4, 3);
    assert_eq!(f.qword(event(49)), EP1);
    assert_eq!(f.dword(event(50) + 8), 21 << 24);
    assert_eq!(f.qword(event(51)), 0);
    let h = restore(&h, &f);
    ptr(&h, ERDP, event(51) | 10);
    assert_eq!(f.qword(event(51)), EP1 + 16);
    assert_eq!(f.dword(event(51) + 8), 1 << 24);
    assert_eq!(f.qword(OUT + 104), EP1 + 33);
    assert_eq!(f.bytes::<4>(DATA), [0, 0, 4, 0]);
}
