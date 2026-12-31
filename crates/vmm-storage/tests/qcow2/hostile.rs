use crate::common::TempDir;
use std::{fs, path::Path};
use vmm_contracts::VmmError;
use vmm_storage::{BlockBackend, Qcow2Backend, create_qcow2, inspect_image};

const C: usize = 4096;
const MAX: u64 = 64 << 40;
const FORMAT: u32 = 0xe279_2aca;

fn put32(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_be_bytes());
}

fn put64(bytes: &mut [u8], at: usize, value: u64) {
    bytes[at..at + 8].copy_from_slice(&value.to_be_bytes());
}

// Header, L1, refcount table, refcount block, L2, data.
fn fixture() -> Vec<u8> {
    let mut b = vec![0; 6 * C];
    for (at, value) in [
        (0, 0x5146_49fb),
        (4, 3),
        (20, 12),
        (36, 2),
        (56, 1),
        (96, 4),
        (100, 104),
    ] {
        put32(&mut b, at, value);
    }
    for (at, cluster) in [(24, 513), (40, 1), (48, 2), (C, 4), (2 * C, 3), (4 * C, 5)] {
        put64(&mut b, at, cluster * C as u64);
    }
    for i in 0..6 {
        b[3 * C + i * 2 + 1] = 1;
    }
    b
}

fn rejected(path: &Path, bytes: &[u8]) {
    fs::write(path, bytes).unwrap();
    assert!(Qcow2Backend::open_read_only(path).is_err());
    assert!(Qcow2Backend::open_read_write(path).is_err());
    assert_eq!(fs::read(path).unwrap(), bytes);
}

#[test]
fn header_geometry_and_feature_limits_precede_table_allocation() {
    let dir = TempDir::new();
    let path = dir.0.join("header");
    let valid = fixture();
    fs::write(&path, &valid).unwrap();
    Qcow2Backend::open_read_write(&path).unwrap();
    for end in [0, 3, 71, 72, 103, C - 1, 3 * C - 1, 4 * C - 1, 5 * C - 1] {
        rejected(&path, &valid[..end]);
    }
    for (at, v) in [
        (0, 0),
        (4, 1),
        (4, 4),
        (20, 0),
        (20, 8),
        (20, 22),
        (20, u32::MAX),
        (36, 0),
        (36, 1),
        (36, (1 << 22) + 1),
        (36, u32::MAX),
        (56, 0),
        (56, u32::MAX),
        (96, 7),
        (100, 103),
        (100, 105),
        (100, 8192),
    ] {
        let mut b = valid.clone();
        put32(&mut b, at, v);
        rejected(&path, &b);
    }
    for (at, v) in [
        (24, MAX + 512),
        (24, u64::MAX - 511),
        (72, 8),
        (72, 1 << 63),
    ] {
        let mut b = valid.clone();
        put64(&mut b, at, v);
        rejected(&path, &b);
    }
    let mut b = valid;
    put32(&mut b, 100, 112);
    b[104] = 1;
    rejected(&path, &b);
}

#[test]
fn maximum_geometry_round_trips_and_larger_sizes_never_create_files() {
    let dir = TempDir::new();
    let path = dir.0.join("large");
    for (size, bits) in [(MAX + 512, 21), (512, 8), (512, 22), (MAX, 9)] {
        assert!(create_qcow2(&path, size, bits, None).is_err());
        assert!(!path.exists());
    }
    create_qcow2(&path, MAX, 21, None).unwrap();
    assert_eq!(inspect_image(&path).unwrap().virtual_size, MAX);
    let disk = Qcow2Backend::open_read_only(&path).unwrap();
    let mut data = [9; 512];
    disk.read_at(MAX - 512, &mut data).unwrap();
    assert_eq!(data, [0; 512]);
    drop(disk);
    let mut b = fs::read(&path).unwrap();
    put64(&mut b, 24, MAX + 512);
    // Extra L1 entry makes coverage sufficient despite the excessive size.
    put32(&mut b, 36, 129);
    rejected(&path, &b);
    assert!(inspect_image(&path).is_err());
}

#[test]
fn overlapping_misaligned_or_unreachable_table_offsets_fail_all_openers() {
    let dir = TempDir::new();
    let path = dir.0.join("layout");
    let c = C as u64;
    for (at, v) in [
        (40, 0),
        (48, 0),
        (40, c + 512),
        (48, c),
        (40, 2 * c),
        (40, 6 * c),
        (48, 6 * c),
        (40, u64::MAX - 4095),
        (48, u64::MAX - 4095),
        (C, c),
        (C, 2 * c),
        (C, 3 * c),
        (C, 6 * c),
        (C, 4 * c + 512),
        (C, 1 << 63),
        (C + 8, 4 * c),
        (2 * C, 0),
        (2 * C, c),
        (2 * C, 2 * c),
        (2 * C, 4 * c),
        (2 * C, 6 * c),
        (2 * C, (3 * c) | (1 << 63)),
        (2 * C + 8, 3 * c),
    ] {
        let mut b = fixture();
        put64(&mut b, at, v);
        rejected(&path, &b);
        assert!(inspect_image(&path).is_err(), "{at} {v}");
    }
    let mut b = fixture();
    put32(&mut b, 36, 513);
    rejected(&path, &b);
}

#[test]
fn lazy_data_checks_protect_metadata_and_reject_compressed_descriptors() {
    let dir = TempDir::new();
    let path = dir.0.join("data");
    let c = C as u64;
    for entry in [
        c,
        2 * c,
        3 * c,
        4 * c,
        6 * c,
        5 * c + 512,
        1 << 63,
        1 << 62,
        (1 << 62) | 1,
        u64::MAX,
    ] {
        let mut b = fixture();
        put64(&mut b, 4 * C, entry);
        fs::write(&path, &b).unwrap();
        let mut dst = [7; 512];
        let disk = Qcow2Backend::open_read_only(&path).unwrap();
        assert!(disk.read_at(0, &mut dst).is_err());
        assert_eq!(dst, [7; 512]);
        drop(disk);
        assert!(Qcow2Backend::open_read_write(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), b);
    }
    let mut b = fixture();
    put64(&mut b, C + 8, 5 * c);
    fs::write(&path, b).unwrap();
    let disk = Qcow2Backend::open_read_only(&path).unwrap();
    assert!(disk.read_at(0, &mut [0; 512]).is_err());
}

fn backing(bytes: &[u8]) -> Vec<u8> {
    let mut b = fixture();
    put64(&mut b, 8, 128);
    put32(&mut b, 16, bytes.len() as u32);
    b[128..128 + bytes.len()].copy_from_slice(bytes);
    b
}

#[test]
fn malformed_backing_lengths_paths_and_extensions_fail_without_resolution() {
    let dir = TempDir::new();
    let path = dir.0.join("backing");
    for name in [
        b"".as_slice(),
        b"abc\0x",
        b"\xff",
        b"../base",
        b"sub\\..\\base",
        b"file:stream",
        &[b'a'; 1024],
    ] {
        let b = backing(name);
        rejected(&path, &b);
        assert!(inspect_image(&path).is_err());
    }
    for offset in [0, 96, 105, 4095, u64::MAX] {
        let mut b = backing(b"base");
        put64(&mut b, 8, offset);
        rejected(&path, &b);
        assert!(inspect_image(&path).is_err());
    }
    for (kind, len) in [
        (0, 1),
        (FORMAT, 0),
        (FORMAT, 17),
        (FORMAT, u32::MAX),
        (123, u32::MAX),
    ] {
        let mut b = backing(b"base");
        put32(&mut b, 104, kind);
        put32(&mut b, 108, len);
        rejected(&path, &b);
        assert!(inspect_image(&path).is_err());
    }
    let mut b = backing(b"base");
    put64(&mut b, 8, 115);
    put32(&mut b, 104, FORMAT);
    put32(&mut b, 108, 3);
    b[112..115].copy_from_slice(b"raw");
    rejected(&path, &b);
    assert!(inspect_image(&path).is_err());
    put64(&mut b, 8, 120);
    b[120..124].copy_from_slice(b"base");
    fs::write(&path, &b).unwrap();
    assert!(matches!(
        inspect_image(&path),
        Err(VmmError::Storage(e)) if e.contains("missing extension terminator")
    ));
    put64(&mut b, 8, 144);
    b.copy_within(104..120, 120);
    b[136..144].fill(0);
    b[144..148].copy_from_slice(b"base");
    fs::write(&path, &b).unwrap();
    assert!(matches!(inspect_image(&path), Err(VmmError::Storage(e)) if e.contains("duplicate")));
    let mut b = fixture();
    put32(&mut b, 104, FORMAT);
    put32(&mut b, 108, 3);
    b[112..115].copy_from_slice(b"raw");
    rejected(&path, &b);
}

#[test]
fn depth_limit_counts_the_outer_image() {
    let dir = TempDir::new();
    fs::write(dir.0.join("00"), fixture()).unwrap();
    for i in 1..=16 {
        let name = format!("{:02}", i - 1);
        fs::write(dir.0.join(format!("{i:02}")), backing(name.as_bytes())).unwrap();
    }
    assert!(Qcow2Backend::open_read_only(dir.0.join("15")).is_ok());
    assert!(matches!(
        Qcow2Backend::open_read_only(dir.0.join("16")),
        Err(VmmError::Storage(e)) if e.contains("depth")
    ));
}

#[test]
fn canonical_backing_must_remain_under_overlay_parent() {
    let dir = TempDir::new();
    let base = dir.0.join("outside.raw");
    fs::write(&base, [5; 512]).unwrap();
    let sub = dir.0.join("sub");
    fs::create_dir(&sub).unwrap();
    let overlay = sub.join("overlay");
    for name in [Path::new("../outside.raw"), &base] {
        assert!(matches!(
            create_qcow2(&overlay, 512, 12, Some(name)),
            Err(VmmError::Storage(_))
        ));
        assert!(!overlay.exists());
        rejected(&overlay, &backing(name.to_str().unwrap().as_bytes()));
        fs::remove_file(&overlay).unwrap();
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(base, sub.join("link")).unwrap();
        rejected(&overlay, &backing(b"link"));
    }
}
