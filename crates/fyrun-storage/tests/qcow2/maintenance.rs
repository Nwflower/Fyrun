use crate::common::TempDir;
use fyrun_storage::{
    BackingPolicy, BlockBackend, Qcow2ImageBackend as Disk, RawImageBackend, create_qcow2,
    inspect_image,
};
use std::{fs, path::Path};

fn long(b: &[u8], at: usize) -> u64 {
    u64::from_be_bytes(b[at..at + 8].try_into().unwrap())
}

fn sector(d: &dyn BlockBackend, at: u64, expected: u8) {
    let mut data = [0; 512];
    d.read_at(at, &mut data).unwrap();
    assert_eq!(data, [expected; 512]);
}

fn clean(path: &Path) {
    let report = Disk::check(path).unwrap();
    assert!(report.valid, "{report:?}");
    assert_eq!(
        report.allocated_clusters,
        inspect_image(path).unwrap().allocated_clusters
    );
}

#[test]
fn grow_switches_multicluster_root_and_preserves_snapshot_and_pending_writes() {
    let tmp = TempDir::new();
    let path = tmp.0.join("grow");
    create_qcow2(&path, 512, 9, None).unwrap();
    let mut d = Disk::open_read_write(&path).unwrap();
    d.write_at(0, &[1; 512]).unwrap();
    d.create_snapshot("before").unwrap();
    d.write_at(0, &[2; 512]).unwrap();
    d.resize(1024).unwrap();
    assert_eq!(long(&fs::read(&path).unwrap(), 40), 512);
    let size = 65 * 64 * 512;
    d.resize(size).unwrap();
    assert_eq!(d.caps().capacity_bytes, size);
    let bytes = fs::read(&path).unwrap();
    assert_eq!(long(&bytes, 72), 0);
    assert_ne!(long(&bytes, 40), 512);
    let block = long(&bytes, long(&bytes, 48) as usize) as usize;
    assert_eq!(&bytes[block + 2..block + 4], &[0, 0]);
    sector(&d, 0, 2);
    sector(&d, size - 512, 0);
    d.write_at(size - 512, &[3; 512]).unwrap();
    d.flush().unwrap();
    drop(d);
    clean(&path);
    let mut d = Disk::open_read_write(&path).unwrap();
    sector(&d, size - 512, 3);
    for bad in [0, 512, size + 1, (64 << 40) + 512, 64 << 40] {
        assert!(d.resize(bad).is_err());
    }
    d.apply_snapshot("before").unwrap();
    sector(&d, 0, 1);
    sector(&d, size - 512, 0);
    d.delete_snapshot("before").unwrap();
    drop(d);
    clean(&path);
    assert!(
        Disk::open_read_only(&path)
            .unwrap()
            .resize(size + 512)
            .is_err()
    );
}

#[test]
fn raw_growth_checks_sector_size_and_refuses_truncation() {
    let tmp = TempDir::new();
    let path = tmp.0.join("raw");
    let mut d = RawImageBackend::create_sparse(&path, 4096, 4096).unwrap();
    d.write_at(0, &[7; 4096]).unwrap();
    for bad in [0, 512, 4608, (64 << 40) + 4096] {
        assert!(d.resize(bad).is_err());
    }
    d.resize(8192).unwrap();
    assert_eq!(d.caps().capacity_bytes, 8192);
    assert_eq!(fs::read(&path).unwrap(), [[7; 4096], [0; 4096]].concat());
}

#[test]
fn rebase_preserves_unknown_extensions_and_all_roots_or_leaves_file_untouched() {
    let tmp = TempDir::new();
    let path = tmp.0.join("overlay");
    create_qcow2(&path, 1024, 9, None).unwrap();
    let d = Disk::open_read_write(&path).unwrap();
    d.write_at(512, &[7; 512]).unwrap();
    d.create_snapshot("s").unwrap();
    drop(d);
    let mut b = fs::read(&path).unwrap();
    let ext = [0x12, 0x34, 0x56, 0x78, 0, 0, 0, 3, 1, 2, 3, 4, 5, 6, 7, 8];
    b[104..120].copy_from_slice(&ext);
    fs::write(&path, &b).unwrap();
    for bad in ["x\0y", "overlay", &"a".repeat(380), &"b".repeat(1024)] {
        assert!(Disk::rebase_backing(&path, Some(bad), Some("raw")).is_err());
        assert_eq!(fs::read(&path).unwrap(), b);
    }
    Disk::rebase_backing(&path, Some("missing"), Some("qcow2")).unwrap();
    clean(&path);
    fs::write(tmp.0.join("base"), [9; 1024]).unwrap();
    Disk::rebase_backing(&path, Some("base"), Some("raw")).unwrap();
    let changed = fs::read(&path).unwrap();
    assert_eq!(&changed[104..120], &ext);
    assert_eq!(&changed[128..131], b"raw");
    assert_eq!(&changed[512..], &b[512..]);
    let d = Disk::open_read_only(&path).unwrap();
    sector(&d, 0, 9);
    sector(&d, 512, 7);
    assert_eq!(d.list_snapshots().unwrap()[0].name, "s");
    drop(d);
    Disk::rebase_backing(&path, None, None).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b);
    clean(&path);
}

#[test]
fn explicit_root_controls_every_hop() {
    let tmp = TempDir::new();
    let root = tmp.0.join("root");
    let sub = root.join("vm");
    fs::create_dir_all(&sub).unwrap();
    let path = sub.join("overlay");
    let middle = root.join("middle");
    create_qcow2(&path, 512, 12, None).unwrap();
    create_qcow2(&middle, 512, 12, None).unwrap();
    fs::write(root.join("base"), [5; 512]).unwrap();
    fs::write(tmp.0.join("outside"), [6; 512]).unwrap();
    Disk::rebase_backing(&middle, Some("base"), Some("raw")).unwrap();
    Disk::rebase_backing(&path, Some("../middle"), Some("qcow2")).unwrap();
    assert!(Disk::open_read_only(&path).is_err());
    assert!(Disk::open_read_write(&path).is_err());
    assert!(inspect_image(&path).is_err());
    let open = || {
        Disk::open_with_backing_policy(&path, true, BackingPolicy::WithinRoots(vec![root.clone()]))
    };
    sector(&open().unwrap(), 0, 5);
    Disk::rebase_backing(&middle, Some("../outside"), Some("raw")).unwrap();
    assert!(open().is_err());
    let other = tmp.0.join("other");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("base"), [7; 512]).unwrap();
    Disk::rebase_backing(&middle, Some("../other/base"), Some("raw")).unwrap();
    assert!(open().is_err());
    let roots = |roots: &[&std::path::Path]| {
        let roots = roots.iter().map(|root| root.to_path_buf()).collect();
        Disk::open_with_backing_policy(&path, true, BackingPolicy::WithinRoots(roots))
    };
    sector(&roots(&[&root, &other]).unwrap(), 0, 7);
    assert!(roots(&[&other]).is_err());
    fs::remove_file(other.join("base")).unwrap();
    let missing = roots(&[&root, &other]).err().unwrap().to_string();
    assert!(
        missing.contains("other") && missing.contains("base"),
        "{missing}"
    );
    Disk::rebase_backing(&middle, Some("vm/overlay"), Some("qcow2")).unwrap();
    assert!(open().is_err());
}

#[test]
fn autoclear_only_after_full_validation_and_never_on_read() {
    let tmp = TempDir::new();
    let path = tmp.0.join("features");
    create_qcow2(&path, 512, 12, None).unwrap();
    let mut b = fs::read(&path).unwrap();
    b[88] = 128;
    b[87] = 1;
    fs::write(&path, &b).unwrap();
    clean(&path);
    drop(Disk::open_read_only(&path).unwrap());
    assert_eq!(fs::read(&path).unwrap(), b);
    drop(Disk::open_read_write(&path).unwrap());
    let mut expected = b.clone();
    expected[88] = 0;
    assert_eq!(fs::read(&path).unwrap(), expected);
    for at in [72, 3 * 4096 + 1, 3 * 4096 + 23] {
        let mut bad = b.clone();
        bad[at] ^= 1;
        fs::write(&path, &bad).unwrap();
        let report = Disk::check(&path).unwrap();
        assert!(!report.valid && !report.errors.is_empty());
        assert!(Disk::open_read_write(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), bad);
    }
}

#[test]
fn legacy_snapshot_defaults_are_pinned_before_growth() {
    let tmp = TempDir::new();
    for extra in [0usize, 8] {
        let path = tmp.0.join(format!("legacy{extra}"));
        create_qcow2(&path, 512, 9, None).unwrap();
        let d = Disk::open_read_write(&path).unwrap();
        d.create_snapshot("legacy").unwrap();
        drop(d);
        let mut b = fs::read(&path).unwrap();
        let at = long(&b, 64) as usize;
        b[at + 36..at + 40].copy_from_slice(&(extra as u32).to_be_bytes());
        b.copy_within(at + 64..at + 71, at + 40 + extra);
        if extra == 8 {
            b.truncate(at + 40 + extra + 7);
        }
        b[at + 8..at + 12].copy_from_slice(&2u32.to_be_bytes());
        b[at + 32..at + 36].copy_from_slice(&512u32.to_be_bytes());
        fs::write(&path, &b).unwrap();
        let mut d = Disk::open_read_write(&path).unwrap();
        let s = &d.list_snapshots().unwrap()[0];
        assert_eq!(s.vm_state_size, if extra == 0 { 512 } else { 0 });
        assert_eq!(s.icount, None);
        d.resize(4 << 20).unwrap();
        drop(d);
        clean(&path);
        let b = fs::read(&path).unwrap();
        assert_eq!(long(&b, long(&b, 64) as usize + 48), 512);
    }
}
