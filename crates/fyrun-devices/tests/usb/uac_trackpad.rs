use super::support::*;
use fyrun_types::{AudioBackend, AudioDirection, AudioFormat};

struct BusTest {
    h: Arc<XhciController>,
    f: Arc<Fabric>,
    ctrl: u64,
    event: u64,
}
impl BusTest {
    fn start(h: Arc<XhciController>, f: Arc<Fabric>, audio: bool) -> Self {
        write(&h, P8, 16 | CSC);
        reset_p8(&h, &f);
        f.set_address();
        f.trb(CMD, 0, 0, kind(9));
        f.trb(CMD + 16, IN, 0, kind(11) | SLOT);
        write(&h, DB, 0);
        let endpoints: &[(u32, u32, u64)] = if audio {
            &[(2, 1, EP1), (5, 5, 0xb000)]
        } else {
            &[(3, 7, EP1)]
        };
        let mut mask = 1;
        for &(id, ty, ring) in endpoints {
            mask |= 1 << id;
            let ctx = IN + 32 * (id as u64 + 1);
            let size = if audio { 192 } else { 64 };
            f.word(ctx + 4, size << 16 | ty << 3);
            f.put(ctx + 8, &(ring | 1).to_le_bytes());
            f.word(IN + 32, (id << 27) | (1 << 20));
        }
        f.word(IN + 4, mask);
        f.trb(CMD + 32, IN, 0, kind(12) | SLOT);
        write(&h, DB, 0);
        for n in 0..3 {
            assert_eq!(f.cc(n), 1)
        }
        let mut b = Self {
            h,
            f,
            ctrl: EP0,
            event: 3,
        };
        b.request([0x80, 6, 0, 1, 0, 0, 18, 0]);
        assert_eq!(b.f.bytes::<2>(DATA), [18, 1]);
        b.request([0x80, 6, 0, 2, 0, 0, 9, 0]);
        let [lo, hi] = b.f.bytes(DATA + 2);
        b.request([0x80, 6, 0, 2, 0, 0, lo, hi]);
        assert_eq!(b.f.bytes::<1>(DATA + 4), [if audio { 3 } else { 1 }]);
        let mut pos = 0;
        let mut interfaces = vec![];
        let mut eps = vec![];
        while pos < u16::from_le_bytes([lo, hi]) as u64 {
            let [n, t] = b.f.bytes(DATA + pos);
            assert!(n >= 2);
            if t == 4 {
                interfaces.push(b.f.bytes::<4>(DATA + pos + 2));
            }
            if t == 5 {
                eps.push(b.f.bytes::<2>(DATA + pos + 2));
            }
            pos += u64::from(n);
        }
        assert_eq!(pos, u16::from_le_bytes([lo, hi]) as u64);
        if audio {
            assert_eq!(
                interfaces,
                [
                    [0, 0, 0, 1],
                    [1, 0, 0, 1],
                    [1, 1, 1, 1],
                    [2, 0, 0, 1],
                    [2, 1, 1, 1]
                ]
            );
            assert_eq!(eps, [[1, 13], [0x82, 13]]);
        } else {
            assert_eq!(interfaces, [[0, 0, 1, 3]]);
            assert_eq!(eps, [[0x81, 3]]);
        }
        b.request([0, 9, 1, 0, 0, 0, 0, 0]);
        b
    }
    fn request(&mut self, s: [u8; 8]) {
        let input = s[0] & 128 != 0;
        let len = u16::from_le_bytes([s[6], s[7]]) as u32;
        let trt = if len == 0 { 0 } else { 2 + u32::from(input) };
        self.f.trb(
            self.ctrl,
            u64::from_le_bytes(s),
            8,
            kind(2) | IDT | (trt << 16),
        );
        self.ctrl += 16;
        if len != 0 {
            self.f
                .trb(self.ctrl, DATA, len, kind(3) | if input { DIR } else { 0 });
            self.ctrl += 16;
        }
        self.f.trb(
            self.ctrl,
            0,
            0,
            kind(4) | IOC | if input && len != 0 { 0 } else { DIR },
        );
        self.ctrl += 16;
        write(&self.h, DB + 4, 1);
        assert_eq!(self.f.cc(self.event), 1, "setup {s:?}");
        self.event += 1;
    }
    fn pcm(&mut self, offset: u64, input: bool) {
        let (ring, dci) = if input { (0xb000, 5) } else { (EP1, 2) };
        self.f.trb(ring + offset, DATA, 192, kind(5) | IOC);
        write(&self.h, DB + 4, dci);
        assert_eq!(self.f.cc(self.event), 1);
        self.event += 1;
    }
}
#[derive(Default)]
struct Log {
    opened: usize,
    closed: usize,
    pcm: Vec<u8>,
}
struct Pcm(AudioDirection, Arc<Mutex<Log>>);
impl AudioBackend for Pcm {
    fn direction(&self) -> AudioDirection {
        self.0
    }
    fn open_stream(&self, format: AudioFormat) -> Result<(), VmmError> {
        assert_eq!(
            format,
            AudioFormat {
                sample_rate_hz: 48000,
                channels: 2,
                bits_per_sample: 16
            }
        );
        self.1.lock().unwrap().opened += 1;
        Ok(())
    }
    fn write_frames(&self, bytes: &[u8]) -> Result<usize, VmmError> {
        assert_eq!(self.0, AudioDirection::Output);
        self.1.lock().unwrap().pcm.extend_from_slice(bytes);
        Ok(bytes.len() / 4)
    }
    fn read_frames(&self, bytes: &mut [u8]) -> Result<usize, VmmError> {
        assert_eq!(self.0, AudioDirection::Input);
        bytes.fill(0x55);
        Ok(bytes.len() / 4)
    }
    fn close_stream(&self) -> Result<(), VmmError> {
        self.1.lock().unwrap().closed += 1;
        Ok(())
    }
}
fn save(h: &XhciController) -> Vec<u8> {
    let mut s = vec![];
    h.save_to(&mut s).unwrap();
    s
}
fn roundtrip(h: &XhciController) {
    h.quiesce().unwrap();
    let s = save(h);
    let mut bad = s.clone();
    bad.push(0);
    assert!(h.load_from(1, &mut bad.as_slice()).is_err());
    assert_eq!(save(h), s);
    h.load_from(1, &mut s.as_slice()).unwrap();
    assert_eq!(save(h), s);
    h.resume().unwrap();
}
#[test]
fn duplex_audio_both_revisions() {
    for class in [AudioClass::Uac1, AudioClass::Uac2] {
        let (h, f) = new();
        let log = Arc::new(Mutex::new(Log::default()));
        let device = UsbAudioDevice::new(
            class,
            Some(Box::new(Pcm(AudioDirection::Output, log.clone()))),
            Some(Box::new(Pcm(AudioDirection::Input, log.clone()))),
        )
        .unwrap();
        h.attach_audio(8, device).unwrap();
        let mut b = BusTest::start(h, f, true);
        for iface in [1, 2] {
            b.request([1, 11, 1, 0, iface, 0, 0, 0]);
            b.request([0x81, 10, 0, 0, iface, 0, 1, 0]);
            assert_eq!(b.f.bytes::<1>(DATA), [1]);
        }
        let cur = if class == AudioClass::Uac1 {
            for (req, v) in [(0x82, -24576i16), (0x83, 0), (0x84, 256)] {
                b.request([0xa1, req, 0, 2, 0, 2, 2, 0]);
                assert_eq!(b.f.bytes::<2>(DATA), v.to_le_bytes());
            }
            0x81
        } else {
            b.request([0xa1, 2, 0, 2, 0, 2, 8, 0]);
            assert_eq!(b.f.bytes::<8>(DATA), [1, 0, 0, 160, 0, 0, 0, 1]);
            b.request([0xa1, 1, 0, 1, 0, 7, 4, 0]);
            assert_eq!(b.f.dword(DATA), 48000);
            b.request([0xa1, 2, 0, 1, 0, 7, 14, 0]);
            assert_eq!(b.f.dword(DATA + 6), 48000);
            1
        };
        b.f.put(DATA, &(-1536i16).to_le_bytes());
        b.request([0x21, 1, 0, 2, 0, 2, 2, 0]);
        b.request([0xa1, cur, 0, 2, 0, 2, 2, 0]);
        assert_eq!(b.f.bytes::<2>(DATA), (-1536i16).to_le_bytes());
        b.f.put(DATA, &[0, 16].repeat(96));
        b.pcm(0, false);
        assert_eq!(log.lock().unwrap().pcm, 2053i16.to_le_bytes().repeat(96));
        b.f.put(DATA, &[1]);
        b.request([0x21, 1, 0, 1, 0, 2, 1, 0]);
        roundtrip(&b.h);
        b.request([0xa1, cur, 0, 1, 0, 2, 1, 0]);
        assert_eq!(b.f.bytes::<1>(DATA), [1]);
        b.f.put(DATA, &[0xff; 192]);
        b.pcm(16, false);
        assert_eq!(log.lock().unwrap().pcm[192..], [0; 192]);
        b.pcm(0, true);
        assert_eq!(b.f.bytes::<192>(DATA), [0x55; 192]);
        for iface in [1, 2] {
            b.request([1, 11, 0, 0, iface, 0, 0, 0]);
        }
        let log = log.lock().unwrap();
        assert_eq!((log.opened, log.closed), (2, 2));
    }
}
fn fingers() -> [TouchContact; 5] {
    std::array::from_fn(|i| TouchContact {
        id: i as u8 + 7,
        tip: true,
        confidence: true,
        x: 123 + i as u16,
        y: 999,
    })
}
#[test]
fn five_fingers_nak_wake_and_restore() {
    let (h, f) = new();
    h.attach_trackpad(8).unwrap();
    let mut b = BusTest::start(h, f, false);
    let config_length = b.f.bytes::<2>(DATA + 18 + 7);
    b.request([0x81, 6, 0, 33, 0, 0, 9, 0]);
    let [lo, hi] = b.f.bytes(DATA + 7);
    assert_eq!([lo, hi], config_length);
    assert_ne!(hi, 0);
    b.request([0x81, 6, 0, 34, 0, 0, lo, hi]);
    let mut report = vec![0; usize::from(u16::from_le_bytes([lo, hi]))];
    b.f.read_gpa(Gpa(DATA), &mut report).unwrap();
    assert!(report.starts_with(&[5, 13, 9, 5, 0xa1, 1]));
    assert_eq!(report.last(), Some(&0xc0)); // End Collection at wDescriptorLength
    let scan_time = [9, 0x56, 0x27, 255, 255, 0, 0, 0x47, 255, 255, 0, 0];
    assert!(
        report
            .windows(scan_time.len())
            .any(|item| item == scan_time)
    );
    b.request([0xa1, 1, 2, 3, 0, 0, 2, 0]);
    assert_eq!(b.f.bytes::<2>(DATA), [2, 5]);
    b.request([0xa1, 3, 0, 0, 0, 0, 1, 0]);
    assert_eq!(b.f.bytes::<1>(DATA), [1]);
    let f = &b.f;
    let h = &b.h;
    for i in 0..3 {
        f.trb(EP1 + 16 * i, DATA + 64 * i, 35, kind(1) | IOC);
    }
    write(h, DB + 4, 3);
    assert_eq!(f.event(b.event), 0);
    h.touch(8, &fingers(), true).unwrap();
    assert_eq!(f.cc(b.event), 1);
    for i in 0..5 {
        assert_eq!(
            f.bytes::<6>(DATA + 1 + 6 * i),
            [3, 7 + i as u8, 123 + i as u8, 0, 231, 3]
        );
    }
    assert_eq!(f.bytes::<4>(DATA + 31), [5, 1, 0, 1]);
    roundtrip(h);
    h.advance_microframes(8).unwrap();
    h.touch(8, &[], false).unwrap();
    assert_eq!(f.bytes::<4>(DATA + 64 + 31), [0, 11, 0, 0]);
    b.event += 2;
    b.request([0x21, 10, 1, 1, 0, 0, 0, 0]);
    b.h.advance_microframes(32).unwrap();
    assert_eq!(b.f.bytes::<4>(DATA + 128 + 31), [0, 51, 0, 0]);
    b.event += 1;
    b.request([0xa1, 1, 1, 1, 0, 0, 35, 0]);
    assert_eq!(b.f.bytes::<35>(DATA), b.f.bytes::<35>(DATA + 128));
    b.h.touch(8, &fingers(), true).unwrap();
    roundtrip(&b.h);
    b.f.trb(EP1 + 48, DATA, 35, kind(1) | IOC);
    write(&b.h, DB + 4, 3);
    assert_eq!(b.f.bytes::<4>(DATA + 31), [5, 52, 0, 1]);
}
#[test]
fn malformed_input_and_queue_bounds() {
    let mut t = UsbTrackpad::default();
    let mut contacts = fingers();
    contacts[1].id = contacts[0].id;
    assert_eq!(t.touch(&contacts, false), Err(UsbError::Stall));
    for _ in 0..128 {
        t.touch(&fingers(), true).unwrap();
    }
    assert_eq!(t.touch(&[], false), Err(UsbError::Nak));
    t.control([0, 9, 1, 0, 0, 0, 0, 0], &mut []).unwrap();
    assert_eq!(t.interrupt(0x81, &mut [0; 34]), Err(UsbError::Babble));
    for _ in 0..128 {
        assert_eq!(t.interrupt(0x81, &mut [0; 35]), Ok(35));
    }
    assert_eq!(t.interrupt(0x81, &mut [0; 35]), Err(UsbError::Nak));
    let mut a = UsbAudioDevice::default();
    assert_eq!(a.isoch(1, &mut [0; 4]), Err(UsbError::Stall));
    assert_eq!(
        a.control([1, 11, 1, 0, 1, 0, 0, 0], &mut []),
        Err(UsbError::Stall)
    );
    a.control([0, 9, 1, 0, 0, 0, 0, 0], &mut []).unwrap();
    assert_eq!(
        a.control([0x21, 1, 0, 2, 0, 2, 2, 0], &mut [1]),
        Err(UsbError::Stall)
    );
}

fn reject_rechecksummed(h: &XhciController, old: &[u8], offset: usize, value: u8) {
    let mut bad = old.to_vec();
    bad[offset] = value;
    let (mut a, mut b) = (1u32, 0u32);
    for v in &bad[12..] {
        a = (a + u32::from(*v)) % 65521;
        b = (b + a) % 65521;
    }
    bad[8..12].copy_from_slice(&((b << 16) | a).to_le_bytes());
    assert!(h.load_from(1, &mut bad.as_slice()).is_err());
    assert_eq!(save(h), old);
}
#[test]
fn invalid_inner_fields_do_not_mutate_live_devices() {
    let (h, _) = new();
    h.attach_audio(8, UsbAudioDevice::default()).unwrap();
    h.attach_trackpad(9).unwrap();
    h.touch(9, &fingers(), true).unwrap();
    h.quiesce().unwrap();
    let s = save(&h);
    // Last five ports empty. Trackpad tag, 10 timing/config bytes, two
    // 35-byte reports separated by a count, preceded by the audio payload.
    let tag = s.len() - 5 - 35 - 2 - 35 - 10 - 1;
    assert_eq!(s[tag], 5);
    assert_eq!(s[tag - 12], 4);
    reject_rechecksummed(&h, &s, tag - 9, 1); // active with configuration zero
    reject_rechecksummed(&h, &s, tag - 5, 1); // off-grid volume
    reject_rechecksummed(&h, &s, tag + 11 + 31, 6); // invalid contact count
    reject_rechecksummed(&h, &s, tag + 11 + 35, 129); // overlong queue
    reject_rechecksummed(&h, &s, tag + 11 + 37 + 8, 7); // duplicate contact id
    h.resume().unwrap();
}
#[test]
fn scan_time_wrap_and_fractional_microframes() {
    let mut t = UsbTrackpad::default();
    t.advance(52428); // 65535 ticks
    t.touch(&[], false).unwrap();
    assert_eq!(&t.report()[32..34], &[255, 255]);
    for expected in [0u16, 1, 2, 4] {
        t.advance(1);
        t.touch(&[], false).unwrap();
        assert_eq!(&t.report()[32..34], &expected.to_le_bytes());
    }
}
