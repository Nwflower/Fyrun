use super::support::*;
use std::sync::atomic::Ordering::SeqCst;
use vmm_contracts::{BusAccessResult::Fault, MmioHandler, MsiMessage};

#[test]
fn edk2_two_pairs_and_highest_qid_share_a_namespace() {
    let mut g = Guest::new(false, true);
    assert_eq!(g.run(0, cmd(9, 0, 0, 7, 0x003f_001f), 0), 0xf000f);
    assert_eq!(g.run(0, cmd(10, 0, 0, 7, 0), 0), 0xf000f);
    for id in [1, 2, 16] {
        g.create(id, 0);
    }
    g.run(0, cmd(9, 0, 0, 7, 0), 0xc);
    g.run(0, cmd(5, 0, 0x30000, 0x70011, 3), 0x101);
    assert_eq!(g.dev.mmio_write(db(17), &[0; 4]), Fault);
    assert_eq!(g.dev.mmio_write(db(16), &[0; 2]), Fault);
    assert_eq!(g.dev.mmio_write(db(2), &[0xff; 4]), Fault);
    assert_eq!(g.read(0x1c), 1);
    g.put(0x30000, &[0x61; 4096]);
    g.put(0x32000, &[0x62; 4096]);
    g.put(0x34000, &[0x63; 4096]);
    g.put(0x35ff8, &0x36000u64.to_le_bytes());
    g.put(
        0x36000,
        [0x32000u64, 0x34000].map(u64::to_le_bytes).as_flattened(),
    );
    let mut write = cmd(1, 1, 0x30000, 10, 0);
    write[8] = 0x35ff8;
    write[12] = 23;
    g.submit(1, write);
    let mut read = cmd(2, 1, 0x37000, 18, 0);
    read[12] = 7;
    g.submit(2, read);
    g.submit(16, cmd(0, u32::MAX, 0, 0, 0));
    assert_eq!(g.bytes(0x37000, 4096), [0x62; 4096]);
    assert_eq!(g.disk.flushes.load(SeqCst), 2);
    for id in [2, 1, 16] {
        assert!(g.irq.high.load(SeqCst));
        g.reap(id, 0);
    }
    assert!(!g.irq.high.load(SeqCst));
    g.run(0, cmd(0, 0, 0, 2, 0), 0);
    g.run(0, cmd(1, 0, sq(2), 0x70002, 0x10001), 0);
    g.run(0, cmd(4, 0, 0, 2, 0), 0);
    g.run(0, cmd(0, 0, 0, 1, 0), 0);
    g.run(0, cmd(4, 0, 0, 1, 0), 0x10c);
    g.submit(2, cmd(0, 1, 0, 0, 0));
    assert_eq!(g.bytes(cq(1) + 24, 4), 0x20001u32.to_le_bytes());
    g.write(db(1) + 4, 2);
    g.run(0, cmd(0, 0, 0, 2, 0), 0);
    g.run(0, cmd(4, 0, 0, 1, 0), 0);
    g.run(0, cmd(0, 0, 0, 2, 0), 0x101);
}

#[test]
fn absent_vwc_rejects_feature_and_acknowledges_flush_without_backend_io() {
    for (read_only, supports_flush) in [(true, true), (false, false)] {
        let mut disk = Disk::new(read_only, false);
        disk.supports_flush = supports_flush;
        let mut g = Guest::with_disk(disk);
        g.run(0, cmd(6, 0, 0x30000, 1, 0), 0);
        assert_eq!(g.bytes(0x30000 + 525, 1), [0]);
        for sel in 0..=3 {
            g.run(0, cmd(10, 0, 0, 6 | (sel << 8), 0), 2);
        }
        for value in [0, 1] {
            g.run(0, cmd(9, 0, 0, 6, value), 2);
        }
        g.create(1, 0);
        g.run(1, cmd(0, 1, 0, 0, 0), 0);
        g.run(1, cmd(0, u32::MAX, 0, 0, 0), 0);
        g.run(1, cmd(0, 2, 0, 0, 0), 0xb);
        assert_eq!(g.disk.flushes.load(SeqCst), 0);
    }
}

#[test]
fn cache_fua_flush_failure_and_abort() {
    let mut g = Guest::new(false, true);
    g.run(0, cmd(6, 0, 0x30000, 1, 0), 0);
    assert_eq!(g.bytes(0x30000 + 520, 6), [4, 0, 0, 0, 0, 1]);
    assert_eq!(g.run(0, cmd(8, 0, 0, 0xffff, 0), 0), 1);
    g.run(0, cmd(9, 0, 0, 7, u32::MAX), 2);
    assert_eq!(g.run(0, cmd(9, 0, 0, 7, 0x10001), 0), 0x10001);
    for (fid, value) in [(6, 1), (8, 0x0204), (11, 0x100)] {
        g.run(0, cmd(9, 0, 0, fid, value), 0);
        assert_eq!(g.run(0, cmd(10, 0, 0, fid, 0), 0), value);
        assert_eq!(g.run(0, cmd(10, 0, 0, fid | 0x100, 0), 0), 0);
    }
    g.create(1, 0);
    let mut write = cmd(1, 1, 0x30000, 0, 0);
    g.run(1, write, 0);
    assert_eq!(g.disk.flushes.load(SeqCst), 0);
    write[12] = 1 << 30;
    g.run(1, write, 0);
    assert_eq!(g.disk.flushes.load(SeqCst), 1);
    g.disk.fail.store(true, SeqCst);
    g.run(0, cmd(9, 0, 0, 6, 0), 6);
    assert_eq!(g.run(0, cmd(10, 0, 0, 6, 0), 0), 1);
    g.run(0, cmd(9, 0, 0, 6, 0), 0);
    assert_eq!(g.disk.flushes.load(SeqCst), 3);
    g.disk.fail.store(true, SeqCst);
    g.run(1, cmd(0, 1, 0, 0, 0), 6);
    assert_eq!(g.disk.flushes.load(SeqCst), 4);
}

#[test]
fn trim_validates_all_ranges_before_discard_and_honors_caps() {
    for (ro, trim) in [(false, true), (false, false), (true, true)] {
        let mut g = Guest::new(ro, trim);
        g.create(1, 0);
        g.put(0x30000, &[0xaa; 512]);
        g.run(1, cmd(1, 1, 0x30000, 2, 0), if ro { 0x182 } else { 0 });
        let mut dsm = cmd(9, 1, 0x30ff0, 1, 4);
        dsm[8] = 0x32000;
        g.put(
            0x30ff0,
            [0u32, 3, 2, 0].map(u32::to_le_bytes).as_flattened(),
        );
        g.put(
            0x32000,
            [0u32, 1, u32::MAX, u32::MAX]
                .map(u32::to_le_bytes)
                .as_flattened(),
        );
        g.run(1, dsm, if ro { 0x182 } else { 0x80 });
        assert!(g.disk.discards.lock().unwrap().is_empty());
        g.put(
            0x32000,
            [0u32, 1, 511, 0].map(u32::to_le_bytes).as_flattened(),
        );
        g.run(1, dsm, if ro { 0x182 } else { 0 });
        let ranges = g.disk.discards.lock().unwrap();
        if trim && !ro {
            assert_eq!(*ranges, [(1024, 1536), (511 * 512, 512)]);
        } else {
            assert!(ranges.is_empty());
        }
        assert_eq!(
            g.disk.data.lock().unwrap()[1024],
            if ro || trim { 0 } else { 0xaa }
        );
    }
}

#[test]
fn smart_error_log_lengths_offsets_and_invalid_lid() {
    let mut g = Guest::new(false, true);
    g.create(1, 0);
    g.run(1, cmd(2, 1, 0x34000, 0, 0), 0);
    g.run(1, cmd(1, 1, 0x34000, 0, 0), 0);
    g.run(1, cmd(2, 1, 0x34000, 512, 0), 0x80);
    g.put(0x30000, &[0xcc; 513]);
    g.run(0, cmd(2, u32::MAX, 0x30000, 0x7f0002, 0), 0);
    let page = g.bytes(0x30000, 513);
    assert_eq!(page[3], 100);
    for off in [64, 80] {
        assert_eq!(&page[off..off + 16], &1u128.to_le_bytes());
    }
    // NVMe 1.4c Fig. 198. A range error logs one entry, not a media error.
    assert_eq!(&page[160..176], &[0; 16]);
    assert_eq!(&page[176..192], &1u128.to_le_bytes());
    assert_eq!(&page[192..200], &[0; 8]);
    assert_eq!(page[512], 0xcc);
    g.run(0, cmd(2, u32::MAX, 0x31000, 0xf0001, 0), 0);
    assert_eq!(g.bytes(0x31000, 8), 1u64.to_le_bytes());
    assert_eq!(g.bytes(0x31008, 6), [1, 0, 3, 0, 1, 1]);
    let mut part = cmd(2, u32::MAX, 0x32000, 0x10002, 0);
    part[12] = 80;
    g.run(0, part, 0);
    assert_eq!(g.bytes(0x32000, 8), 1u64.to_le_bytes());
    part[12] = 509;
    g.run(0, part, 2);
    g.run(0, cmd(2, 0, 0x31000, 0xffff0002, 0xffff), 2);
    g.run(0, cmd(2, 0, 0x31000, 0xff, 0), 0x109);
}

#[test]
fn msix_capability_vectors_masks_pba_retry_and_intx_fallback() {
    let mut g = Guest::new(false, true);
    for (offset, width, value) in [
        (0x41, 1, 0x80),
        (0x80, 4, 0x100011),
        (0x84, 4, TABLE as u32),
        (0x88, 4, PBA as u32),
    ] {
        assert_eq!(g.dev.config_read(offset, width).unwrap(), value);
    }
    g.dev.config_write(0x83, 1, 0x80).unwrap();
    for v in [0, 2, 16] {
        g.vector(v, v == 16);
    }
    g.run(0, cmd(5, 0, cq(1), 0x70001, 0x110003), 0x108);
    g.create(1, 16);
    g.create(2, 2);
    assert_eq!(g.irq.messages.lock().unwrap().len(), 5);
    g.submit(1, cmd(0, 1, 0, 0, 0));
    g.submit(1, cmd(0, 1, 0, 0, 0));
    assert!(!g.irq.high.load(SeqCst));
    assert_eq!(g.read(PBA), 1 << 16);
    g.write(PBA, 0);
    assert_eq!(g.read(PBA), 1 << 16);
    g.run(2, cmd(0, 1, 0, 0, 0), 0);
    g.dev.config_write(0x82, 2, 0xc000).unwrap();
    g.write(TABLE + 16 * 16 + 12, 0);
    g.run(2, cmd(0, 1, 0, 0, 0), 0);
    assert_eq!(g.read(PBA), (1 << 16) | 4);
    g.dev.config_write(0x82, 2, 0x8000).unwrap();
    assert_eq!(g.read(PBA), 0);
    assert_eq!(
        &g.irq.messages.lock().unwrap()[5..],
        &[
            MsiMessage {
                address: 0x1_fee0_2000,
                data: 0x42
            },
            MsiMessage {
                address: 0x1_fee0_2000,
                data: 0x42
            },
            MsiMessage {
                address: 0x1_fee1_0000,
                data: 0x50
            },
        ]
    );
    g.irq.fail.store(true, SeqCst);
    let tail = g.prepare(2, cmd(0, 1, 0, 0, 0));
    assert_eq!(g.dev.mmio_write(db(2), &tail.to_le_bytes()), Fault);
    assert_eq!(g.read(PBA), 4);
    g.write(db(2), tail);
    assert_eq!(g.read(PBA), 0);
    g.reap(2, 0);
    g.dev.config_write(0x82, 2, 0).unwrap();
    assert!(g.irq.high.load(SeqCst));
    g.reap(1, 0);
    g.reap(1, 0);
    assert!(!g.irq.high.load(SeqCst));
}

#[test]
fn coalescing_threshold_and_batch_end_both_signal() {
    let mut g = Guest::new(false, true);
    g.dev.config_write(0x82, 2, 0x8000).unwrap();
    g.vector(1, false);
    g.create(1, 1);
    g.run(0, cmd(9, 0, 0, 8, 0xff01), 0);
    for _ in 0..3 {
        g.prepare(1, cmd(0, 1, 0, 0, 0));
    }
    g.write(db(1), 3);
    assert_eq!(g.irq.messages.lock().unwrap().len(), 2);
    for _ in 0..3 {
        g.reap(1, 0);
    }
}
