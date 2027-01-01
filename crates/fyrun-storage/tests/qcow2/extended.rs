use crate::common::TempDir;
use fyrun_storage::{
    BlockBackend, Qcow2Backend as Disk, convert_qcow2_to_raw, create_qcow2, inspect_image,
    qcow2_img::{compact_qcow2, map_image},
};
use std::{fs, path::Path};

fn put(b: &mut [u8], at: usize, n: u64) {
    b[at..at + 8].copy_from_slice(&n.to_be_bytes());
}

fn valid(p: &Path) {
    let report = Disk::check(p).unwrap();
    assert!(report.valid, "{report:?}");
    assert_eq!(
        report.allocated_clusters,
        inspect_image(p).unwrap().allocated_clusters
    );
}

fn extended(path: &Path, base: Option<&Path>) {
    create_qcow2(path, 131072, 16, base).unwrap();
    let mut b = fs::read(path).unwrap();
    put(&mut b, 72, 16);
    fs::write(path, b).unwrap();
}

#[test]
fn subcluster_copy_up_zero_masks_snapshot_and_conversion() {
    let tmp = TempDir::new();
    let path = tmp.0.join("image");
    let base = tmp.0.join("base");
    let mut expected = vec![9; 131072];
    fs::write(&base, &expected).unwrap();
    extended(&path, Some(Path::new("base")));
    let disk = Disk::open_read_write(&path).unwrap();
    disk.write_at(512, &[1; 512]).unwrap();
    expected[512..1024].fill(1);
    disk.discard(2048, 2048).unwrap();
    expected[2048..4096].fill(0);
    disk.write_at(65024, &[7; 1024]).unwrap();
    expected[65024..66048].fill(7);
    disk.create_snapshot("base").unwrap();
    disk.write_at(2048, &[3; 512]).unwrap();
    disk.write_at(4096, &[4; 512]).unwrap();
    disk.discard(0, 2048).unwrap();
    disk.flush().unwrap();
    let online = Disk::check(&path).unwrap();
    assert!(
        !online.valid && online.in_use && online.incomplete,
        "{online:?}"
    );
    let mut buf = vec![0; 131072];
    disk.read_at(0, &mut buf).unwrap();
    assert_eq!(&buf[..2048], &[0; 2048]);
    assert_eq!(&buf[2048..2560], &[3; 512]);
    assert_eq!(&buf[2560..4096], &[0; 1536]);
    assert_eq!(&buf[4096..4608], &[4; 512]);
    assert_eq!(&buf[4608..], &expected[4608..]);
    disk.apply_snapshot("base").unwrap();
    disk.delete_snapshot("base").unwrap();
    drop(disk);
    valid(&path);
    let rows = map_image(&path).unwrap();
    assert!(rows[0].data && rows[0].length == 2048 && rows[0].depth == 0);
    assert!(rows[1].zero && rows[1].present && rows[1].length == 2048);
    assert_eq!((rows[2].start, rows[2].depth), (4096, 1));
    let copy = tmp.0.join("compact");
    compact_qcow2(&path, &copy, None).unwrap();
    fs::write(&base, vec![6; 131072]).unwrap();
    expected[4096..63488].fill(6);
    expected[67584..].fill(6);
    for (i, p) in [&path, &copy].into_iter().enumerate() {
        valid(p);
        assert_eq!(fs::read(p).unwrap()[79], 16);
        let flat = tmp.0.join(format!("flat{i}"));
        convert_qcow2_to_raw(p, &flat).unwrap();
        let data = fs::read(flat).unwrap();
        assert_eq!(data.iter().zip(&expected).position(|(a, b)| a != b), None);
        assert_eq!(data.len(), expected.len());
    }
}

#[test]
fn extended_geometry_and_bitmap_validation() {
    let tmp = TempDir::new();
    let p = tmp.0.join("image");
    extended(&p, None);
    let mut disk = Disk::open_read_write(&p).unwrap();
    let next = 65536 * 4096;
    disk.resize(next + 512).unwrap();
    disk.write_at(next, &[5; 512]).unwrap();
    disk.write_at(0, &[7; 512]).unwrap();
    drop(disk);
    valid(&p);
    let mut sector = [0; 512];
    Disk::open_read_only(&p)
        .unwrap()
        .read_at(next, &mut sector)
        .unwrap();
    assert_eq!(sector, [5; 512]);
    let b = fs::read(&p).unwrap();
    let l1 = u64::from_be_bytes(b[40..48].try_into().unwrap()) as usize;
    let table = (u64::from_be_bytes(b[l1..l1 + 8].try_into().unwrap()) & !(1 << 63)) as usize;
    for (slot, n) in [(table, 0), (table, 1), (table + 8, 1 | (1 << 32))] {
        let mut bad = b.clone();
        put(&mut bad, slot, n);
        fs::write(&p, bad).unwrap();
        assert!(!Disk::check(&p).unwrap().valid);
        assert!(Disk::open_read_write(&p).is_err());
        assert!(map_image(&p).is_err());
    }
}

// zlib.compress(b"A" * 4096); the enclosed deflate stream uses dynamic codes.
const Z: &[u8] = &[
    120, 156, 237, 193, 1, 13, 0, 0, 0, 194, 160, 108, 239, 95, 202, 30, 14, 40, 0, 0, 0, 224, 221,
    0, 255, 173, 16, 61,
];

#[test]
fn packed_deflate_crosses_host_boundary_and_overwrites_via_cow() {
    let tmp = TempDir::new();
    let p = tmp.0.join("packed");
    let c = 4096;
    create_qcow2(&p, 8192, 12, None).unwrap();
    let mut bytes = fs::read(&p).unwrap();
    bytes.resize(7 * c, 0);
    put(&mut bytes, c, (4 * c as u64) | (1 << 63));
    let start = 6 * c - 9;
    put(&mut bytes, 4 * c, 1 << 62 | 1 << 58 | start as u64);
    put(&mut bytes, 4 * c + 8, 1 << 62 | (6 * c + 13) as u64);
    bytes[start..start + Z.len() - 6].copy_from_slice(&Z[2..Z.len() - 4]);
    bytes[6 * c + 13..6 * c + 13 + Z.len()].copy_from_slice(Z);
    for (host, count) in [(4, 1), (5, 1), (6, 2)] {
        bytes[3 * c + 2 * host + 1] = count;
    }
    fs::write(&p, &bytes).unwrap();
    valid(&p);
    let raw = tmp.0.join("flat");
    convert_qcow2_to_raw(&p, &raw).unwrap();
    assert_eq!(fs::read(&raw).unwrap(), vec![b'A'; 8192]);
    let disk = Disk::open_read_write(&p).unwrap();
    disk.create_snapshot("compressed").unwrap();
    disk.write_at(512, &[7; 512]).unwrap();
    disk.flush().unwrap();
    let online = Disk::check(&p).unwrap();
    assert!(
        !online.valid && online.in_use && online.incomplete,
        "{online:?}"
    );
    let mut expected = [b'A'; 8192];
    expected[512..1024].fill(7);
    let mut data = [0; 8192];
    disk.read_at(0, &mut data).unwrap();
    assert_eq!(data, expected);
    disk.delete_snapshot("compressed").unwrap();
    disk.write_at(4096, &[2; 512]).unwrap();
    drop(disk);
    valid(&p);
    expected[4096..4608].fill(2);
    Disk::open_read_only(&p)
        .unwrap()
        .read_at(0, &mut data)
        .unwrap();
    assert_eq!(data, expected);
    bytes[start] = 7;
    fs::write(&p, bytes).unwrap();
    assert!(!Disk::check(&p).unwrap().valid);
    assert!(
        Disk::open_read_only(&p)
            .unwrap()
            .read_at(0, &mut data)
            .is_err()
    );
}

#[test]
fn reports_zstd_before_modifying_the_image() {
    let tmp = TempDir::new();
    let p = tmp.0.join("image");
    extended(&p, None);
    let mut bytes = fs::read(&p).unwrap();
    bytes[79] |= 8;
    bytes[103] = 112;
    bytes[104] = 1;
    fs::write(&p, &bytes).unwrap();
    let error = Disk::open_read_write(&p).unwrap_err().to_string();
    assert!(error.contains("zstd") && error.contains("convert"));
    assert_eq!(fs::read(p).unwrap(), bytes);
}

#[test]
fn compressed_extended_entry_becomes_a_fully_allocated_cluster() {
    let tmp = TempDir::new();
    let p = tmp.0.join("mixed");
    const C: usize = 16384;
    create_qcow2(&p, C as u64, 14, None).unwrap();
    let mut bytes = fs::read(&p).unwrap();
    bytes.resize(6 * C, 0);
    put(&mut bytes, 72, 16);
    put(&mut bytes, C, (4 * C) as u64);
    put(&mut bytes, 4 * C, (1 << 62) | (5 * C) as u64);
    bytes[3 * C + 9] = 1;
    bytes[3 * C + 11] = 1;
    let compressed = [
        237, 193, 49, 1, 0, 0, 0, 194, 160, 154, 235, 159, 196, 24, 62, 64, 1, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 111, 3,
    ];
    bytes[5 * C..5 * C + compressed.len()].copy_from_slice(&compressed);
    fs::write(&p, &bytes).unwrap();
    valid(&p);
    let d = Disk::open_read_write(&p).unwrap();
    d.write_at(512, &[1; 512]).unwrap();
    drop(d);
    valid(&p);
    let d = Disk::open_read_only(&p).unwrap();
    let mut out = vec![0; C];
    d.read_at(0, &mut out).unwrap();
    assert_eq!(&out[..512], &[b'X'; 512]);
    assert_eq!(&out[512..1024], &[1; 512]);
    assert!(out[1024..].iter().all(|&b| b == b'X'));
    drop(d);
    put(&mut bytes, 4 * C + 8, 1);
    fs::write(&p, bytes).unwrap();
    assert!(!Disk::check(&p).unwrap().valid);
}
