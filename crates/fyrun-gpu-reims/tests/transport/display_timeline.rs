use crate::common::{REGION, Rig};
use fyrun_gpu_reims::{MAX_DISPLAYS, TIMELINE_SLOTS, TimelinePage, generate_edid};
use fyrun_types::{DisplayMode, Gpa, GuestMemory, VmStateCodec, VmmError};
use std::sync::atomic::{AtomicU64, Ordering};

fn word(d: &[u8], i: usize) -> u32 {
    u16::from_le_bytes([d[i], d[i + 1]]).into()
}

fn mode(w: u32, h: u32, hz: u32) -> DisplayMode {
    DisplayMode {
        width: w,
        height: h,
        refresh_hz: hz,
    }
}

fn base_dtd(d: &[u8]) -> DisplayMode {
    let pair = |i: usize| {
        let hi = u32::from(d[i + 2]);
        let active = u32::from(d[i]) | ((hi >> 4) << 8);
        let blank = u32::from(d[i + 1]) | ((hi & 15) << 8);
        (active, active + blank)
    };
    let (w, x) = pair(2);
    let (h, y) = pair(5);
    assert!(x > w + u32::from(d[8]) + u32::from(d[9]));
    assert!(y > h + u32::from(d[10] >> 4) + u32::from(d[10] & 15));
    mode(w, h, (word(d, 0) * 10000 + x * y / 2) / (x * y))
}

fn preferred(bytes: &[u8]) -> DisplayMode {
    let first = base_dtd(&bytes[54..72]);
    if bytes.len() == 128 {
        return first;
    }
    let c = &bytes[128..];
    assert_eq!(&c[..2], &[2, 3]);
    let mut i = 4;
    let mut native = None;
    let mut preference = None;
    let mut video_codes = &[][..];
    while i < c[2] as usize {
        let end = i + 1 + (c[i] & 31) as usize;
        let payload = &c[i + 1..end];
        match (c[i] >> 5, payload) {
            (2, codes) => video_codes = codes,
            (7, [0x0d, code]) => preference = Some(*code),
            (7, [0x22, 2, d @ ..]) => {
                assert_eq!(d.len(), 20);
                let khz = word(d, 0) + (u32::from(d[2]) << 16) + 1;
                let w = word(d, 4) + 1;
                let h = word(d, 12) + 1;
                let total = u64::from(w + word(d, 6) + 1) * u64::from(h + word(d, 14) + 1);
                let hz = ((u64::from(khz) * 1000 + total / 2) / total) as u32;
                native = Some(mode(w, h, hz));
            }
            _ => {}
        }
        i = end;
    }
    assert_eq!(i, c[2] as usize);
    match preference {
        Some(129) => first,
        Some(145) => native.unwrap(),
        Some(118) if video_codes.contains(&118) => {
            assert_eq!(first, mode(3840, 2160, 60));
            mode(3840, 2160, 120)
        }
        other => panic!("unexpected preference {other:?}"),
    }
}

#[test]
fn retina_blocks_and_preferred_timing_round_trip() {
    for (w, h) in [
        (1920, 1080),
        (2560, 1440),
        (2560, 1600),
        (2560, 1080),
        (3440, 1440),
        (3840, 2160),
        (5120, 2880),
        (5120, 3200),
        (6016, 3384),
        (7680, 4320),
    ] {
        for hz in [60, 120] {
            let requested = mode(w, h, hz);
            let bytes = generate_edid(1, Some(requested)).unwrap();
            assert_eq!(generate_edid(1, Some(requested)).unwrap(), bytes);
            assert_eq!(&bytes[..8], &[0, 255, 255, 255, 255, 255, 255, 0]);
            assert_eq!(&bytes[12..16], &2u32.to_le_bytes());
            assert_eq!(&bytes[18..20], &[1, 4]);
            assert_eq!(&bytes[90..108], b"\0\0\0\xfc\0Reims Display");
            assert_eq!(bytes[126], u8::from(w > 1920));
            assert_eq!(bytes.len(), 128 * (1 + bytes[126] as usize));
            for block in bytes.as_chunks::<128>().0 {
                assert_eq!(block.iter().copied().fold(0u8, u8::wrapping_add), 0);
            }
            let mm = |p: u32| (p as f64 * 25.4 / 220.0).round() as u32;
            assert_eq!(
                u32::from(bytes[66]) | (u32::from(bytes[68] >> 4) << 8),
                mm(w)
            );
            assert_eq!(
                u32::from(bytes[67]) | (u32::from(bytes[68] & 15) << 8),
                mm(h)
            );
            assert_eq!(preferred(&bytes), requested);
        }
    }
}

#[test]
fn scanout_identity_headless_fallback_and_invalid_modes() {
    let r = Rig::new();
    assert!(r.gpu.timeline().is_none());
    assert_eq!(r.gpu.state_version(), 1);
    assert_eq!(
        preferred(&r.gpu.scanout_edid(0).unwrap()),
        mode(1920, 1080, 60)
    );
    assert!(r.gpu.scanout_edid(2).is_err());
    r.gpu.close().unwrap();
    assert!(r.gpu.scanout_edid(0).is_err());
    let r = Rig::with(true, false, false, true);
    let a = r.gpu.scanout_edid(0).unwrap();
    let b = r.gpu.scanout_edid(1).unwrap();
    assert_ne!(a[12..16], b[12..16]);
    assert_eq!(preferred(&a), mode(640, 480, 60));
    assert!(generate_edid(MAX_DISPLAYS, None).is_err());
    for invalid in [
        mode(0, 0, 60),
        mode(1, 1, 60),
        mode(1920, 0, 60),
        mode(65536, 2880, 60),
        mode(65535, 65535, 120),
        mode(u32::MAX, 1080, 120),
        mode(640, u32::MAX, 60),
        mode(1920, 1080, 0),
        mode(640, 480, u32::MAX),
    ] {
        assert!(generate_edid(0, Some(invalid)).is_err());
    }
}

#[test]
fn aligned_page_monotonic_multi_producer_and_reset() {
    assert_eq!(size_of::<TimelinePage>(), 4096);
    assert_eq!(align_of::<TimelinePage>(), 4096);
    assert_eq!(TIMELINE_SLOTS, 504);
    let mut page = TimelinePage::new();
    assert!(page.advance(TIMELINE_SLOTS, 1).is_err());
    assert!(page.poll(usize::MAX).is_err());
    std::thread::scope(|scope| {
        for i in 0..4 {
            let page = &page;
            scope.spawn(move || {
                for n in 1..=5000 {
                    let value = 4 * n + i;
                    page.advance(0, value).unwrap();
                    assert!(page.poll(0).unwrap() >= value);
                }
            });
        }
    });
    assert_eq!(page.poll(0).unwrap(), 20003);
    assert!(!page.advance(0, 20003).unwrap());
    assert!(!page.advance(0, 7).unwrap());
    assert!(page.advance(503, u64::MAX).unwrap());
    assert!(!page.advance(503, 0).unwrap());
    page.reset();
    assert_eq!(page.generation(), 1);
    for i in 0..TIMELINE_SLOTS {
        assert_eq!(page.poll(i).unwrap(), 0);
    }
}

#[test]
fn pinned_mapping_rejects_pre_reset_and_post_close_completions() {
    let r = Rig::with_timeline();
    let timeline = r.gpu.timeline().unwrap();
    let ptr = timeline.as_ptr();
    assert_eq!(ptr.addr() % 4096, 0);
    // SAFETY: The Arc pins this page. Bytes 0..16 are immutable, and the
    // aligned last slot at offset 4088 is accessed only as an AtomicU64.
    let (header, last) = unsafe {
        (
            std::slice::from_raw_parts(ptr, 16),
            &*ptr.add(4088).cast::<AtomicU64>(),
        )
    };
    assert_eq!(&header[..4], b"RTLP");
    assert_eq!(word(header, 4), 1);
    assert_eq!(word(header, 6), 64);
    assert_eq!(&header[8..16], &504u64.to_le_bytes());
    let old = timeline.generation();
    assert!(timeline.complete(old, 503, 99).unwrap());
    assert_eq!(last.load(Ordering::Acquire), 99);
    r.gpu.reset().unwrap();
    assert_eq!(last.load(Ordering::Acquire), 0);
    assert!(timeline.complete(old, 503, 100).is_err());
    let new = timeline.generation();
    r.mock.refuse_quiesce(true);
    assert!(r.gpu.quiesce().is_err());
    assert!(timeline.complete(new, 503, 1).unwrap());
    r.gpu.close().unwrap();
    assert_eq!(last.load(Ordering::Acquire), 0);
    assert!(timeline.complete(timeline.generation(), 503, 2).is_err());
}

#[test]
fn reset_racing_publishers_retires_the_entire_generation() {
    let r = Rig::with_timeline();
    let t = r.gpu.timeline().unwrap();
    let ready = std::sync::Barrier::new(5);
    let old = t.generation();
    std::thread::scope(|scope| {
        for slot in 0..4 {
            let (t, ready) = (&t, &ready);
            scope.spawn(move || {
                assert!(t.complete(old, slot, 1).unwrap());
                ready.wait();
                for value in 2..=100_000 {
                    if t.complete(old, slot, value).is_err() {
                        break;
                    }
                }
            });
        }
        ready.wait();
        r.gpu.reset().unwrap();
    });
    for slot in 0..4 {
        assert_eq!(t.poll(slot).unwrap(), 0);
        assert!(t.complete(t.generation(), slot, 1).unwrap());
    }
}

#[test]
fn staged_fences_rollback_with_bar2_and_backend_then_import_v1() {
    let r = Rig::with_timeline();
    let t = r.gpu.timeline().unwrap();
    assert_eq!(r.gpu.state_version(), 2);
    r.enable();
    r.write(0x30, 7);
    let saved = t.generation();
    t.complete(saved, 0, 41).unwrap();
    t.complete(saved, 503, u64::MAX).unwrap();
    r.gpu.quiesce().unwrap();
    assert!(t.complete(saved, 0, 42).is_err());
    let mut bytes = Vec::new();
    r.gpu.save_to(&mut bytes).unwrap();
    assert_eq!(&bytes[64..68], b"RTLP");
    assert_eq!(&bytes[72..80], &41u64.to_le_bytes());
    r.gpu.resume().unwrap();
    r.gpu.reset().unwrap();
    r.enable();
    let old = t.generation();
    t.complete(old, 1, 999).unwrap();
    r.write(0x30, 9);
    r.mem.write_gpa(Gpa(REGION), &[0x55]).unwrap();
    for case in 0..4 {
        let mut bad = bytes.clone();
        match case {
            0 => bad[68] ^= 1,
            1 => bad.truncate(76),
            2 => bad.push(1),
            _ => {
                bad[24..28].copy_from_slice(&0x8000_0000u32.to_le_bytes());
                r.hv.fail_map.store(true, Ordering::Release);
            }
        }
        r.gpu.quiesce().unwrap();
        assert!(matches!(
            r.gpu.load_from(2, &mut bad.as_slice()),
            Err(VmmError::VmState(_))
        ));
        assert_eq!(t.generation(), old);
        assert_eq!(t.poll(0).unwrap(), 0);
        assert_eq!(t.poll(1).unwrap(), 999);
        assert!(t.complete(old, 0, 1).is_err());
        r.gpu.resume().unwrap();
        assert_eq!(r.read(0x30), 9);
        let mut value = [0];
        r.mem.read_gpa(Gpa(REGION), &mut value).unwrap();
        assert_eq!(value, [0x55]);
    }
    r.gpu.quiesce().unwrap();
    r.gpu.load_from(2, &mut bytes.as_slice()).unwrap();
    assert_eq!(t.poll(0).unwrap(), 41);
    assert_eq!(t.poll(1).unwrap(), 0);
    assert_eq!(t.poll(503).unwrap(), u64::MAX);
    r.gpu.resume().unwrap();
    assert_eq!(r.read(0x30), 7);
    assert!(t.complete(old, 0, 1000).is_err());
    bytes.drain(64..72 + TIMELINE_SLOTS * 8);
    r.gpu.quiesce().unwrap();
    r.gpu.load_from(1, &mut bytes.as_slice()).unwrap();
    r.gpu.resume().unwrap();
    assert_eq!(t.poll(0).unwrap(), 0);
    assert_eq!(t.poll(503).unwrap(), 0);
    assert!(t.complete(t.generation(), 503, 1).unwrap());
}
