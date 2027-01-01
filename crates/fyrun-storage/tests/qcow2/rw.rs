use crate::common::TempDir;
use fyrun_storage::{
    BlockBackend, DiskFormat, Qcow2Backend, Qcow2ReadBackend, convert_qcow2_to_raw,
    convert_raw_to_qcow2, create_qcow2, inspect_image,
};
use fyrun_types::VmmError;
use std::{fs, path::Path};

fn read(disk: &dyn BlockBackend) -> Vec<u8> {
    let mut out = vec![0xaa; disk.caps().capacity_bytes as usize];
    disk.read_at(0, &mut out).unwrap();
    out
}

#[test]
fn seeded_cross_cluster_writes_evict_dirty_l2_and_persist() {
    let dir = TempDir::new();
    let path = dir.0.join("eviction.qcow2");
    let size = 512 * 1025;
    create_qcow2(&path, size, 10, None).unwrap();
    assert!(create_qcow2(&path, size, 10, None).is_err());
    assert!(Qcow2Backend::open_read_write_with_cache(&path, 0).is_err());
    let disk = Qcow2Backend::open_read_write_with_cache(&path, 1).unwrap();
    let mut expected = vec![0; size as usize];
    let mut seed = 1027u32;
    for i in 1..=150 {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        let n = (1 + seed as usize % 7) * 512;
        let at = (seed as usize >> 8) % ((expected.len() - n) / 512 + 1) * 512;
        let part = &mut expected[at..at + n];
        if i % 5 == 0 {
            disk.discard(at as u64, n as u64).unwrap();
            part.fill(0);
        } else {
            part.fill(i);
            disk.write_at(at as u64, part).unwrap();
        }
    }
    disk.write_at(size - 512, &[41; 512]).unwrap();
    expected[size as usize - 512..].fill(41);
    assert_eq!(read(&disk), expected);
    disk.flush().unwrap();
    drop(disk);
    assert_eq!(
        read(&Qcow2Backend::open_read_write(&path).unwrap()),
        expected
    );
    let info = inspect_image(&path).unwrap();
    assert_eq!(info.format, DiskFormat::Qcow2V3);
    assert_eq!(info.cluster_size, 1024);
    assert_eq!(info.virtual_size, size);
    assert!(info.allocated_clusters > 5);
}

#[test]
fn grows_refcount_blocks_and_reuses_trimmed_clusters() {
    let dir = TempDir::new();
    let path = dir.0.join("refs");
    create_qcow2(&path, 512 * 400, 9, None).unwrap();
    let disk = Qcow2Backend::open_read_write_with_cache(&path, 2).unwrap();
    disk.write_at(0, &vec![1; 512 * 300]).unwrap();
    disk.flush().unwrap();
    let before = inspect_image(&path).unwrap().allocated_clusters;
    // Header, L1, refcount table, two refcount blocks, five L2s and 300 data.
    assert_eq!(before, 310);
    let size = fs::metadata(&path).unwrap().len();
    disk.discard(512 * 17, 512 * 260).unwrap();
    disk.flush().unwrap();
    assert_eq!(
        inspect_image(&path).unwrap().allocated_clusters,
        before - 260
    );
    disk.write_at(512 * 17, &vec![3; 512 * 260]).unwrap();
    disk.flush().unwrap();
    drop(disk);
    assert_eq!(fs::metadata(&path).unwrap().len(), size);
    let disk = Qcow2Backend::open_read_write(path).unwrap();
    let bytes = read(&disk);
    assert!(bytes[512 * 17..512 * 277].iter().all(|&v| v == 3));
}

#[test]
fn raw_base_nested_overlays_partial_cow_zero_override_and_short_base() {
    let dir = TempDir::new();
    let base = dir.0.join("base.raw");
    let mid = dir.0.join("mid.qcow2");
    let leaf = dir.0.join("leaf.qcow2");
    let mut expected: Vec<_> = (0..6656).map(|i| (i % 251) as u8).collect();
    fs::write(&base, &expected).unwrap();
    let original = expected.clone();
    expected.resize(12288, 0);
    create_qcow2(&mid, 12288, 12, Some(Path::new("base.raw"))).unwrap();
    let disk = Qcow2Backend::open_read_write(&mid).unwrap();
    disk.write_at(512, &[33; 512]).unwrap();
    expected[512..1024].fill(33);
    drop(disk);
    let before = fs::read(&mid).unwrap();
    create_qcow2(&leaf, 12288, 12, Some(&mid)).unwrap();
    let disk = Qcow2Backend::open_read_write(&leaf).unwrap();
    assert_eq!(read(&disk), expected);
    disk.write_at(1536, &[77; 512]).unwrap();
    expected[1536..2048].fill(77);
    disk.discard(4096, 4096).unwrap();
    expected[4096..8192].fill(0);
    disk.discard(0, 512).unwrap();
    expected[..512].fill(0);
    disk.write_at(5120, &[55; 512]).unwrap();
    expected[5120..5632].fill(55);
    disk.flush().unwrap();
    drop(disk);
    assert_eq!(
        read(&Qcow2Backend::open_read_write(&leaf).unwrap()),
        expected
    );
    assert_eq!(
        inspect_image(&leaf).unwrap().backing_file.as_ref(),
        Some(&mid)
    );
    assert_eq!(fs::read(mid).unwrap(), before);
    assert_eq!(fs::read(base).unwrap(), original);
}

#[test]
fn sparse_conversion_round_trip_preserves_virtual_tail() {
    let dir = TempDir::new();
    let raw = dir.0.join("input");
    let qcow = dir.0.join("qcow");
    let copy = dir.0.join("copy");
    let mut bytes = vec![0; 16 * 4096 + 512];
    bytes[51] = 201;
    bytes[16 * 4096 + 511] = 202;
    fs::write(&raw, &bytes).unwrap();
    convert_raw_to_qcow2(&raw, &qcow, 12).unwrap();
    assert_eq!(inspect_image(&qcow).unwrap().allocated_clusters, 7);
    let raw_info = inspect_image(&raw).unwrap();
    assert_eq!(raw_info.format, DiskFormat::RawSparse);
    assert_eq!(raw_info.virtual_size, bytes.len() as u64);
    assert!(raw_info.allocated_clusters > 0);
    convert_qcow2_to_raw(&qcow, &copy).unwrap();
    assert_eq!(fs::read(&copy).unwrap(), bytes);
    assert!(convert_qcow2_to_raw(&qcow, &raw).is_err());
    assert_eq!(fs::read(&raw).unwrap(), bytes);
}

#[test]
fn partial_last_physical_data_cluster_is_padded_and_writable() {
    let dir = TempDir::new();
    let path = dir.0.join("short");
    create_qcow2(&path, 8192, 12, None).unwrap();
    let disk = Qcow2Backend::open_read_write(&path).unwrap();
    disk.write_at(4096, &[8; 4096]).unwrap();
    drop(disk);
    let file = fs::File::options().write(true).open(&path).unwrap();
    file.set_len(file.metadata().unwrap().len() - 3500).unwrap();
    drop(file);
    let mut expected = vec![0; 8192];
    expected[4096..4096 + 596].fill(8);
    assert_eq!(
        read(&Qcow2ReadBackend::open_read_only(&path).unwrap()),
        expected
    );
    let disk = Qcow2Backend::open_read_write(&path).unwrap();
    disk.write_at(7680, &[6; 512]).unwrap();
    expected[7680..].fill(6);
    drop(disk);
    assert_eq!(read(&Qcow2Backend::open_read_only(path).unwrap()), expected);
}

#[test]
fn v2_rw_and_shared_data_cow_fix_last_copy_flag() {
    let dir = TempDir::new();
    let path = dir.0.join("shared");
    create_qcow2(&path, 8192, 12, None).unwrap();
    let disk = Qcow2Backend::open_read_write(&path).unwrap();
    disk.write_at(0, &[7; 4096]).unwrap();
    drop(disk);
    let mut bytes = fs::read(&path).unwrap();
    let c = 4096;
    bytes[4..8].copy_from_slice(&2u32.to_be_bytes());
    bytes[3 * c + 11] = 2;
    for at in [4 * c, 4 * c + 8] {
        bytes[at..at + 8].copy_from_slice(&(5 * c as u64).to_be_bytes());
    }
    fs::write(&path, bytes).unwrap();
    let disk = Qcow2Backend::open_read_write(&path).unwrap();
    disk.write_at(0, &[9; 512]).unwrap();
    disk.flush().unwrap();
    drop(disk);
    let mut expected = vec![7; 8192];
    expected[..512].fill(9);
    let disk = Qcow2Backend::open_read_write(&path).unwrap();
    assert_eq!(read(&disk), expected);
    assert_eq!(fs::read(&path).unwrap()[4 * c + 8], 128);
    disk.discard(4096, 4096).unwrap();
    expected[4096..].fill(0);
    drop(disk);
    assert_eq!(
        read(&Qcow2Backend::open_read_write(&path).unwrap()),
        expected
    );
}

#[test]
fn reject_malformed_or_unsupported_metadata_without_writing() {
    let dir = TempDir::new();
    let path = dir.0.join("invalid");
    create_qcow2(&path, 4096, 12, None).unwrap();
    let disk = Qcow2Backend::open_read_write(&path).unwrap();
    disk.write_at(0, &[5; 512]).unwrap();
    drop(disk);
    let original = fs::read(&path).unwrap();
    for (at, value) in [(35, 1), (79, 4), (79, 32), (99, 3)] {
        let mut bytes = original.clone();
        bytes[at] = value;
        fs::write(&path, &bytes).unwrap();
        assert!(matches!(
            Qcow2Backend::open_read_write(&path),
            Err(VmmError::Unsupported(_))
        ));
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
    for (at, value) in [(79, 16), (4 * 4096, 192)] {
        let mut bytes = original.clone();
        bytes[at] = value;
        fs::write(&path, &bytes).unwrap();
        assert!(Qcow2Backend::open_read_write(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
    let mut bad = original;
    bad[3 * 4096 + 11] = 0;
    fs::write(&path, &bad).unwrap();
    assert!(Qcow2Backend::open_read_write(&path).is_err());
    assert_eq!(fs::read(&path).unwrap(), bad);
}

#[test]
fn cyclic_backing_is_rejected() {
    let dir = TempDir::new();
    let path = dir.0.join("leaf");
    fs::write(dir.0.join("base"), [0; 512]).unwrap();
    create_qcow2(&path, 4096, 12, Some(Path::new("base"))).unwrap();
    let mut bytes = fs::read(&path).unwrap();
    bytes[128..132].copy_from_slice(b"leaf");
    fs::write(&path, &bytes).unwrap();
    assert!(Qcow2Backend::open_read_write(&path).is_err());
    bytes[108..112].copy_from_slice(&5u32.to_be_bytes());
    bytes[112..117].copy_from_slice(b"qcow2");
    fs::write(&path, bytes).unwrap();
    assert!(Qcow2Backend::open_read_only(path).is_err());
}

#[test]
fn grow_imported_one_cluster_refcount_table_and_reclaim_old_table() {
    // A fully occupied 8 MiB host range with 512-byte clusters. Four L1 clusters,
    // one refcount table, 64 blocks, 256 L2 tables, followed by contiguous data.
    const C: usize = 512;
    const LIMIT: usize = 64 * 256;
    const DATA: usize = 326;
    let dir = TempDir::new();
    let path = dir.0.join("grow");
    let mut b = vec![0; LIMIT * C];
    for (at, value) in [
        (0, 0x514649fbu32),
        (4, 3),
        (20, 9),
        (36, 256),
        (56, 1),
        (96, 4),
        (100, 104),
    ] {
        b[at..at + 4].copy_from_slice(&value.to_be_bytes());
    }
    let mut put = |at: usize, value: u64| b[at..at + 8].copy_from_slice(&value.to_be_bytes());
    put(24, (LIMIT * C) as u64);
    put(40, C as u64);
    put(48, (5 * C) as u64);
    for i in 0..64 {
        put(5 * C + 8 * i, ((6 + i) * C) as u64);
    }
    for i in 0..256 {
        put(C + 8 * i, 1 << 63 | ((70 + i) * C) as u64);
    }
    for i in DATA..LIMIT {
        put(70 * C + 8 * (i - DATA), 1 << 63 | (i * C) as u64);
    }
    for i in 0..LIMIT {
        b[6 * C + 2 * i + 1] = 1;
    }
    fs::write(&path, b).unwrap();
    let disk = Qcow2Backend::open_read_write(&path).unwrap();
    let tail = ((LIMIT - 1) * C) as u64;
    disk.write_at(tail, &[78; C]).unwrap();
    disk.flush().unwrap();
    assert_eq!(
        inspect_image(&path).unwrap().allocated_clusters,
        LIMIT as u64 + 3
    );
    disk.write_at(tail - C as u64, &[79; C]).unwrap();
    disk.flush().unwrap();
    drop(disk);
    assert_eq!(fs::metadata(&path).unwrap().len(), ((LIMIT + 4) * C) as u64);
    let disk = Qcow2Backend::open_read_write(&path).unwrap();
    let mut both = [0; 2 * C];
    disk.read_at(tail - C as u64, &mut both).unwrap();
    assert_eq!(both[..C], [79; C]);
    assert_eq!(both[C..], [78; C]);
}
