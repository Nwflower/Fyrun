#![deny(unsafe_code)]

use super::support::*;
use std::{sync::atomic::Ordering::SeqCst, thread, time::Duration};
use vmm_contracts::{BusAccessResult::Fault, MmioHandler, VmStateCodec};

const BUF: u32 = 0x30000;
const OUT: u32 = 0x32000;
const APST: u32 = 0x0c;

fn set(g: &mut Guest, fid: u32, value: u32, status: u32) -> u32 {
    g.run(0, cmd(9, 0, BUF, fid, value), status)
}

fn get(g: &mut Guest, fid: u32) -> u32 {
    g.run(0, cmd(10, 0, OUT, fid, 0), 0)
}

fn save(g: &Guest) -> Vec<u8> {
    let mut bytes = Vec::new();
    g.dev.save_to(&mut bytes).unwrap();
    assert_eq!(bytes.len(), 1076);
    bytes
}

#[test]
fn nvme_identify_matches_namespace_and_supported_io() {
    let mut g = Guest::new(false, true);
    g.run(0, cmd(6, 0, BUF, 1, 0), 0);
    let id = g.bytes(BUF, 4096);
    assert_eq!(&id[80..84], &0x10400u32.to_le_bytes());
    assert_eq!((id[260], id[263], id[265]), (3, 1, 1));
    assert_eq!(&id[266..268], &343u16.to_le_bytes());
    assert_eq!(&id[520..522], &[4, 0]);
    assert_eq!(id[525], 1);
    assert_eq!(&id[2048..2050], &250u16.to_le_bytes());
    assert_eq!(&id[2050..2080], &[0; 30]);
    assert_eq!(&id[2080..2084], &[10, 0, 0, 2]);
    assert_eq!(&id[2084..2092], &10u32.to_le_bytes().repeat(2));
    assert!(id[2092..3072].iter().all(|&b| b == 0));
    g.run(0, cmd(6, 1, BUF, 0, 0), 0);
    assert_eq!(g.bytes(BUF, 24), 512u64.to_le_bytes().repeat(3));
    assert_eq!(g.bytes(BUF + 25, 2), [0, 0]);
    assert_eq!(g.bytes(BUF + 33, 1), [0]); // DLFEAT
    assert_eq!(g.bytes(BUF + 128, 4), [0, 0, 9, 0]);
    g.create(1, 0);
    g.run(1, cmd(8, 1, 0, 0, 0), 1);
}

#[test]
fn nvme_controller_features_select_cache_queue_limits_and_explicit_wake() {
    let mut g = Guest::new(false, true);
    for (fid, default) in [(2, 0), (6, 0), (7, 0xf000f), (APST, 0)] {
        assert_eq!(get(&mut g, fid), default);
        assert_eq!(get(&mut g, fid | 0x300), 4);
        set(&mut g, fid | (1 << 31), 0, 0x10d);
        g.run(0, cmd(10, 0, OUT, fid | 0x400, 0), 2);
    }
    assert_eq!(set(&mut g, 7, 0x8000_0003, 0), 0xf0003);
    assert_eq!(get(&mut g, 7), 0xf0003);
    set(&mut g, 7, 0, 0xc);
    set(&mut g, 6, 1, 0);
    assert_eq!(get(&mut g, 6), 1);
    set(&mut g, 6, 0, 0);
    assert_eq!(g.disk.flushes.load(SeqCst), 1);
    g.create(1, 0);
    set(&mut g, 2, 0x41, 0);
    for bad in [2, 31, 0x60, 0x100] {
        set(&mut g, 2, bad, 2);
    }
    assert_eq!(get(&mut g, 2), 0x41);
    assert_eq!(get(&mut g, 0x102), 0);
    assert_eq!(get(&mut g, 0x202), 0);
    assert_eq!(g.read(0x1c), 1);
    g.run(1, cmd(2, 1, BUF, 0, 0), 0);
    assert_eq!(get(&mut g, 2), 0x40);
}

#[test]
fn nvme_apst_table_is_transactional_across_prps_and_selectors() {
    let mut g = Guest::new(false, true);
    let mut table = [0; 256];
    table[..4].copy_from_slice(&0xffff_ff08u32.to_le_bytes());
    let mut command = cmd(9, 0, BUF + 0xffc, APST, 1);
    command[8] = BUF + 0x1000;
    g.put(command[6], &table);
    g.run(0, command, 0);
    command[8] = OUT;
    g.run(0, command, 2);
    for (index, byte) in [(0, 0), (0, 16), (0, 9), (4, 1), (15, 1), (255, 1)] {
        let mut bad = table;
        bad[index] = byte;
        g.put(BUF, &bad);
        set(&mut g, APST, 0, 2);
    }
    set(&mut g, APST, 2, 2);
    g.run(0, cmd(9, 0, BUF + 1, APST, 1), 0x13);
    g.run(0, cmd(9, 0, 0x100000, APST, 1), 4);
    assert_eq!(get(&mut g, APST), 1);
    assert_eq!(g.bytes(OUT, 256), table);
    assert_eq!(get(&mut g, 0x300 | APST), 4);
    assert_eq!(g.bytes(OUT, 256), table);
    for sel in [0x100, 0x200] {
        g.put(OUT, &[0xcc; 256]);
        assert_eq!(get(&mut g, sel | APST), 0);
        assert_eq!(g.bytes(OUT, 256), [0; 256]);
    }
    g.put(BUF, &[0; 256]);
    set(&mut g, APST, 0, 0);
    assert_eq!(get(&mut g, APST), 0);
    assert_eq!(g.bytes(OUT, 256), [0; 256]);
}

#[test]
fn nvme_idle_apst_does_not_cut_the_link_or_block_io() {
    let mut g = Guest::new(false, true);
    g.create(1, 0);
    g.put(BUF, &0x108u32.to_le_bytes());
    set(&mut g, APST, 1, 0);
    thread::sleep(Duration::from_millis(5));
    assert_eq!(get(&mut g, 2), 1);
    assert_eq!(g.read(0x1c), 1);
    set(&mut g, APST, 0, 0);
    g.run(1, cmd(0, 1, 0, 0, 0), 0);
    assert_eq!(get(&mut g, 2), 0);
}

fn range(g: &Guest, index: u32, start: u64, blocks: u32) {
    let addr = BUF + 16 * index;
    g.put(addr + 4, &blocks.to_le_bytes());
    g.put(addr + 8, &start.to_le_bytes());
}

#[test]
fn nvme_dsm_checks_the_last_of_256_ranges_before_discard_or_flush() {
    for trim in [true, false] {
        let mut g = Guest::new(false, trim);
        g.create(1, 0);
        range(&g, 0, 1, 3);
        let dsm = cmd(9, 1, BUF, 255, 4);
        for (start, blocks) in [(u64::MAX, 2), (511, 2), (1, u32::MAX), (512, 1)] {
            range(&g, 255, start, blocks);
            g.run(1, dsm, 0x80);
        }
        g.run(1, cmd(9, 1, BUF, 256, 4), 2);
        g.run(1, cmd(9, 1, BUF, 0, 12), 2);
        g.run(1, cmd(9, 1, BUF, 0, 3), 0);
        assert!(g.disk.discards.lock().unwrap().is_empty());
        assert_eq!(g.disk.flushes.load(SeqCst), 0);
        range(&g, 255, 511, 1);
        g.run(1, dsm, 0);
        assert_eq!(g.disk.flushes.load(SeqCst), usize::from(trim));
        if trim {
            assert_eq!(
                *g.disk.discards.lock().unwrap(),
                [(512, 1536), (511 * 512, 512)]
            );
            g.disk.fail.store(true, SeqCst);
            g.run(1, dsm, 6);
            set(&mut g, 6, 1, 0);
            g.run(1, dsm, 0);
            assert_eq!(g.disk.flushes.load(SeqCst), 2);
        } else {
            assert!(g.disk.discards.lock().unwrap().is_empty());
        }
    }
}

fn check_link(g: &Guest) {
    assert_eq!(g.dev.config_read(0x40, 4).unwrap(), 0x0002_8010);
    assert_eq!(g.dev.config_read(0x4c, 4).unwrap(), 0x11);
    assert_eq!(g.dev.config_read(0x50, 4).unwrap(), 0x0011_0000);
    assert_eq!(g.dev.config_read(0x80, 4).unwrap(), 0x8010_0011);
    assert_eq!(g.dev.pci_config().unwrap().bar0_gpa(), 0xe000_0000);
    assert_eq!(g.read(TABLE + 24), 0x41);
}

#[test]
fn nvme_resume_preserves_link_pending_msix_and_stalled_doorbell_once_reset_drops_them() {
    let mut g = Guest::new(false, true);
    g.dev.config_write(0x10, 4, 0xe000_0000).unwrap();
    g.dev.config_write(0x82, 2, 0x8000).unwrap();
    g.dev.config_write(0x50, 2, 3).unwrap(); // no advertised ASPM
    g.vector(0, false);
    g.vector(1, true);
    g.create(1, 1);
    check_link(&g);
    g.put(BUF, &0xffff_ff08u32.to_le_bytes());
    set(&mut g, APST, 1, 0);
    set(&mut g, 2, 0x21, 0);
    g.submit(1, cmd(0, 1, 0, 0, 0));
    assert_eq!(g.read(PBA), 2);
    g.dev.config_write(4, 2, 2).unwrap();
    g.submit(1, cmd(0, 1, 0, 0, 0));
    g.dev.quiesce().unwrap();
    let bytes = save(&g);
    assert_eq!(g.read(0x1c), 1);
    g.dev.resume().unwrap();
    g.write(0x14, 0);
    assert_eq!(g.read(0x1c), 0);
    assert_eq!(g.read(PBA), 0);
    check_link(&g);
    g.dev.config_write(4, 2, 6).unwrap();
    g.write(0x14, CC);
    assert_eq!(g.dev.mmio_write(db(1), &1u32.to_le_bytes()), Fault);
    g.dev.quiesce().unwrap();
    g.dev.load_from(1, &mut bytes.as_slice()).unwrap();
    assert_eq!(save(&g), bytes);
    assert_eq!(g.read(0x1c), 1);
    check_link(&g);
    g.dev.resume().unwrap();
    let before = g.disk.flushes.load(SeqCst);
    assert_eq!(g.read(PBA), 2);
    assert_eq!(g.bytes(cq(1) + 16, 16), [0; 16]);
    g.dev.config_write(4, 2, 6).unwrap();
    g.dev.resume().unwrap();
    assert_eq!(g.disk.flushes.load(SeqCst), before + 1);
    g.write(TABLE + 28, 0);
    assert_eq!(g.read(PBA), 0);
    assert_eq!(
        g.irq
            .messages
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m.data == 0x41)
            .count(),
        1
    );
    g.reap(1, 0);
    g.reap(1, 0);
    assert_eq!(get(&mut g, 2), 0x20);
    assert_eq!(get(&mut g, APST), 1);
    assert_eq!(g.bytes(OUT, 256), g.bytes(BUF, 256));
    g.write(0x14, 0);
    g.write(0x14, CC);
    g.submitted.fill(0);
    g.consumed.fill(0);
    assert_eq!(get(&mut g, 2), 0);
    assert_eq!(get(&mut g, APST), 0);
    assert_eq!(g.bytes(OUT, 256), [0; 256]);
    g.create(1, 1);
    g.run(1, cmd(0, 1, 0, 0, 0), 0);
}

#[test]
fn nvme_backend_without_flush_can_suspend_and_restore_in_ps1() {
    let mut disk = Disk::new(false, false);
    disk.supports_flush = false;
    let mut g = Guest::with_disk(disk);
    g.create(1, 0);
    set(&mut g, 2, 1, 0);
    g.dev.quiesce().unwrap();
    let bytes = save(&g);
    g.dev.load_from(1, &mut bytes.as_slice()).unwrap();
    g.dev.resume().unwrap();
    assert_eq!(get(&mut g, 2), 1);
    assert_eq!(g.read(0x1c), 1);
    g.run(1, cmd(0, 1, 0, 0, 0), 0);
    assert_eq!(get(&mut g, 2), 0);
    assert_eq!(g.disk.flushes.load(SeqCst), 0);
}

#[test]
fn nvme_resealed_link_down_or_impossible_power_state_cannot_replace_live_queues() {
    let mut g = Guest::new(false, true);
    g.create(1, 0);
    g.submit(1, cmd(0, 1, 0, 0, 0));
    g.dev.quiesce().unwrap();
    let bytes = save(&g);
    // v1 header, five PCI dwords, 17 MSI-X entries, PBA, mask and CC.
    const CSTS: usize = 27 + 5 * 4 + 17 * 16 + 3 * 4;
    const FEATURES: usize = CSTS + 24;
    for (offset, value) in [
        (CSTS, u32::MAX),
        (FEATURES, 2),          // APSTE
        (FEATURES + 8, 2),      // PS > NPSS
        (FEATURES + 12, 0x100), // operational target
        (FEATURES + 16, 0x110), // unsupported target
        (FEATURES + 20, 1),     // elapsed without a timer
    ] {
        let mut bad = bytes.clone();
        bad[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        let (body, checksum) = bad.split_at_mut(bytes.len() - 4);
        let mut crc = u32::MAX;
        for &byte in body.iter() {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
            }
        }
        checksum.copy_from_slice(&(!crc).to_le_bytes());
        assert!(g.dev.load_from(1, &mut bad.as_slice()).is_err());
        assert_eq!(save(&g), bytes);
    }
    g.dev.resume().unwrap();
    assert_eq!(g.read(0x1c), 1);
    g.reap(1, 0);
}
