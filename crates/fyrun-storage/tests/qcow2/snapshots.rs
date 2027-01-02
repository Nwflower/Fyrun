use crate::common::TempDir;
use fyrun_storage::{BlockBackend, Qcow2Backend, create_qcow2, inspect_image};
use std::{fs, path::Path};

const C: usize = 4096;
const MASK: u64 = 0x00ff_ffff_ffff_fe00;

fn long(data: &[u8], at: usize) -> u64 {
    u64::from_be_bytes(data[at..at + 8].try_into().unwrap())
}
fn check(d: &Qcow2Backend, expected: &[u8]) {
    let mut actual = vec![0xee; expected.len()];
    d.read_at(0, &mut actual).unwrap();
    assert_eq!(actual, expected);
}

#[test]
fn rollback_is_repeatable_and_snapshots_survive_reopen() {
    let dir = TempDir::new();
    let path = dir.0.join("disk");
    let mut a = vec![0; C * 6];
    a[..2 * C].fill(0xa1);
    create_qcow2(&path, a.len() as u64, 12, None).unwrap();
    let d = Qcow2Backend::open_read_write_with_cache(&path, 1).unwrap();
    d.write_at(0, &a[..2 * C]).unwrap();
    let s1 = d.create_snapshot("s1").unwrap();
    let bytes = fs::read(&path).unwrap();
    let l1 = long(&bytes, 40) as usize;
    let l2 = long(&bytes, l1) as usize;
    assert_eq!(long(&bytes, s1.l1_table_offset as usize), l2 as u64);
    assert_eq!(long(&bytes, l2) >> 63, 0);
    let mut b = a.clone();
    b[C + 512..4 * C].fill(0xb2);
    d.write_at((C + 512) as u64, &b[C + 512..4 * C]).unwrap();
    let s2 = d.create_snapshot("s2").unwrap();
    assert_ne!(s1.id, s2.id);
    let copy = fs::read(&path).unwrap();
    assert_ne!(long(&copy, l1) & MASK, l2 as u64);
    assert_eq!(bytes[l2..l2 + C], copy[l2..l2 + C]);
    let c = vec![0xc3; C * 6];
    d.write_at(0, &c).unwrap();
    check(&d, &c);
    assert_eq!(d.list_snapshots().unwrap(), [s1.clone(), s2.clone()]);
    d.apply_snapshot("s1").unwrap();
    check(&d, &a);
    d.write_at(0, &vec![0xd4; 3 * C]).unwrap();
    d.apply_snapshot("s2").unwrap();
    check(&d, &b);
    d.delete_snapshot("s1").unwrap();
    check(&d, &b);
    assert_eq!(d.list_snapshots().unwrap(), std::slice::from_ref(&s2));
    drop(d);
    let d = Qcow2Backend::open_read_only(&path).unwrap();
    assert_eq!(d.list_snapshots().unwrap(), std::slice::from_ref(&s2));
    assert!(d.create_snapshot("s3").is_err());
    assert!(d.delete_snapshot("s2").is_err());
    assert!(d.apply_snapshot("s2").is_err());
    check(&d, &b);
    drop(d);
    let d = Qcow2Backend::open_read_write(&path).unwrap();
    check(&d, &b);
    d.discard(0, 3 * C as u64).unwrap();
    d.apply_snapshot("s2").unwrap();
    check(&d, &b);
    d.delete_snapshot("s2").unwrap();
    drop(d);
    let data = fs::read(&path).unwrap();
    assert_eq!(data[60..72], [0; 12]);
    let table = long(&data, long(&data, 40) as usize);
    assert_eq!(table >> 63, 1);
    assert_eq!(long(&data, (table & MASK) as usize) >> 63, 1);
    let d = Qcow2Backend::open_read_write(&path).unwrap();
    assert!(d.list_snapshots().unwrap().is_empty());
    check(&d, &b);
    assert_eq!(inspect_image(path).unwrap().allocated_clusters, 9);
}

#[test]
fn multi_cluster_roots_directories_and_refblocks() {
    let dir = TempDir::new();
    let path = dir.0.join("multi");
    let size = 512 * 64 * 70;
    create_qcow2(&path, size, 9, None).unwrap();
    let disk = Qcow2Backend::open_read_write_with_cache(&path, 1).unwrap();
    disk.write_at(0, &vec![1; 512 * 250]).unwrap();
    disk.write_at(size - 512, &[2; 512]).unwrap();
    let first = "long".repeat(240);
    disk.create_snapshot(&first).unwrap();
    disk.write_at(size - 512, &[3; 512]).unwrap();
    disk.discard(512, 512 * 200).unwrap();
    disk.create_snapshot("two").unwrap();
    drop(disk);
    let disk = Qcow2Backend::open_read_write(&path).unwrap();
    disk.apply_snapshot(&first).unwrap();
    let mut tail = [0; 512];
    disk.read_at(size - 512, &mut tail).unwrap();
    assert_eq!(tail, [2; 512]);
    check(&disk, &vec![1; 512 * 250]);
    disk.apply_snapshot("two").unwrap();
    disk.delete_snapshot(&first).unwrap();
    drop(disk);
    let disk = Qcow2Backend::open_read_write(&path).unwrap();
    disk.read_at(size - 512, &mut tail).unwrap();
    assert_eq!(tail, [3; 512]);
    disk.read_at(512, &mut tail).unwrap();
    assert_eq!(tail, [0; 512]);
}

fn rejected(path: &Path, b: &[u8]) {
    fs::write(path, b).unwrap();
    assert!(Qcow2Backend::open_read_only(path).is_err());
    assert!(Qcow2Backend::open_read_write(path).is_err());
    assert!(inspect_image(path).is_err());
    assert_eq!(fs::read(path).unwrap(), b);
}

#[test]
fn hostile_directory_and_graph_rejected_without_writes() {
    let dir = TempDir::new();
    let path = dir.0.join("hostile");
    create_qcow2(&path, 8192, 12, None).unwrap();
    let d = Qcow2Backend::open_read_write(&path).unwrap();
    d.write_at(0, &[6; C]).unwrap();
    d.create_snapshot("s1").unwrap();
    d.create_snapshot("s2").unwrap();
    let before = fs::read(&path).unwrap();
    for name in ["", "   ", "x\0y", "s1", &"x".repeat(65536)] {
        assert!(d.create_snapshot(name).is_err());
    }
    assert!(d.apply_snapshot("missing").is_err());
    assert!(d.delete_snapshot("missing").is_err());
    drop(d);
    assert_eq!(fs::read(&path).unwrap(), before);
    let table = long(&before, 64) as usize;
    let l1 = long(&before, 40) as usize;
    let l2 = long(&before, l1) as usize;
    let data = long(&before, l2);
    let block = long(&before, long(&before, 48) as usize) as usize;
    let inactive = long(&before, table) as usize;
    for (at, value) in [
        (64, u64::MAX),
        (64, table as u64 + 512),
        (64, before.len() as u64),
        (64, l1 as u64),
        (table, l1 as u64),
        (table, block as u64),
        (table, table as u64),
        (table, data),
        (table, l2 as u64),
        (table, 0),
        (table, inactive as u64 + 512),
        (inactive, table as u64),
        (inactive, block as u64),
        (l2, table as u64),
        (l1, l2 as u64 | 1 << 63),
        (l2, data | 1 << 63),
    ] {
        let mut b = before.clone();
        b[at..at + 8].copy_from_slice(&value.to_be_bytes());
        rejected(&path, &b);
    }
    for at in [60, table + 8, table + 36, table + 20] {
        let mut b = before.clone();
        b[at..at + 4].copy_from_slice(&u32::MAX.to_be_bytes());
        rejected(&path, &b);
    }
    for cluster in [table, inactive, l2, data as usize] {
        let mut b = before.clone();
        b[block + 2 * (cluster / C) + 1] -= 1;
        rejected(&path, &b);
    }
    let mut b = before.clone();
    b[table + 72 + 64] = b'1'; // duplicate ID
    rejected(&path, &b);
    rejected(&path, &before[..table + 39]);
    rejected(&path, &before[..table + 72 + 39]);
    // The second ID and name end at byte 67. Its five padding bytes
    // must be present even though no subsequent entry needs alignment.
    for end in 67..72 {
        rejected(&path, &before[..table + 72 + end]);
    }
    fs::write(&path, &before[..table + 144]).unwrap();
    assert_eq!(
        Qcow2Backend::open_read_only(&path)
            .unwrap()
            .list_snapshots()
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn imported_inactive_flags_are_rebuilt_and_extra_fields_preserved() {
    let dir = TempDir::new();
    let path = dir.0.join("import");
    create_qcow2(&path, 8192, 12, None).unwrap();
    let disk = Qcow2Backend::open_read_write(&path).unwrap();
    disk.write_at(0, &[7; C]).unwrap();
    let saved = disk.create_snapshot("import").unwrap();
    disk.write_at(0, &[9; C]).unwrap();
    drop(disk);
    let mut bytes = fs::read(&path).unwrap();
    let directory = long(&bytes, 64) as usize;
    let root = saved.l1_table_offset as usize;
    let table = long(&bytes, root) as usize;
    bytes[root] |= 128;
    bytes[table] |= 128;
    bytes[directory + 8..directory + 12].copy_from_slice(&2u32.to_be_bytes());
    bytes[directory + 32..directory + 36].copy_from_slice(&1234u32.to_be_bytes());
    bytes[directory + 40..directory + 48].copy_from_slice(&512u64.to_be_bytes());
    bytes[directory + 56..directory + 64].copy_from_slice(&789u64.to_be_bytes());
    fs::write(&path, &bytes).unwrap();
    let disk = Qcow2Backend::open_read_write(&path).unwrap();
    assert_eq!(disk.list_snapshots().unwrap()[0].vm_state_size, 512);
    disk.apply_snapshot("import").unwrap();
    check(&disk, &[7; C]);
    disk.write_at(0, &[8; C]).unwrap();
    disk.create_snapshot("new").unwrap();
    disk.apply_snapshot("import").unwrap();
    check(&disk, &[7; C]);
    drop(disk);
    let current = fs::read(&path).unwrap();
    let dir_at = long(&current, 64) as usize;
    assert_eq!(long(&current, dir_at + 56), 789);
    assert_eq!(current[table..table + C], bytes[table..table + C]);
    check(&Qcow2Backend::open_read_write(&path).unwrap(), &[7; C]);
}

#[test]
fn overflowing_snapshot_refcount_is_rejected_before_dirty() {
    let dir = TempDir::new();
    let path = dir.0.join("overflow");
    const CLUSTER: usize = 1 << 19;
    create_qcow2(&path, CLUSTER as u64 * 65535, 19, None).unwrap();
    let disk = Qcow2Backend::open_read_write(&path).unwrap();
    disk.write_at(0, &[1; 512]).unwrap();
    drop(disk);
    let mut b = fs::read(&path).unwrap();
    let table = (long(&b, long(&b, 40) as usize) & MASK) as usize;
    let data = long(&b, table) & MASK;
    let block = long(&b, long(&b, 48) as usize) as usize;
    let slot = block + 2 * (data as usize / CLUSTER);
    b[slot..slot + 2].copy_from_slice(&u16::MAX.to_be_bytes());
    for entry in b[table..table + 65535 * 8].as_chunks_mut::<8>().0 {
        entry.copy_from_slice(&data.to_be_bytes());
    }
    fs::write(&path, &b).unwrap();
    let disk = Qcow2Backend::open_read_write(&path).unwrap();
    assert!(disk.create_snapshot("bad").is_err());
    assert!(disk.list_snapshots().unwrap().is_empty());
    drop(disk);
    assert_eq!(fs::read(path).unwrap(), b);
}

#[test]
fn legacy_snapshot_labels_round_trip_and_exact_eof_is_checked() {
    let dir = TempDir::new();
    let path = dir.0.join("legacy");
    create_qcow2(&path, 8192, 12, None).unwrap();
    let d = Qcow2Backend::open_read_write(&path).unwrap();
    d.write_at(0, &[7; C]).unwrap();
    d.create_snapshot("12345678").unwrap();
    drop(d);
    let orig = fs::read(&path).unwrap();
    let table = long(&orig, 64) as usize;
    let gbk = b"\xd6\xd0\xce\xc4\xbf\xec\xd5\xd5";
    for name in [&gbk[..], b"\x81", b"", b"\x00a\n", b"\\x{81}"] {
        let mut bytes = orig.clone();
        bytes[table + 14..table + 16].copy_from_slice(&(name.len() as u16).to_be_bytes());
        bytes[table + 56..table + 64].fill(0);
        bytes[table + 64] = 0xff;
        bytes[table + 65..table + 65 + name.len()].copy_from_slice(name);
        bytes.truncate(table + 65 + name.len());
        rejected(&path, &bytes[..bytes.len() - 1]);
        fs::write(&path, &bytes).unwrap();
        let disk = Qcow2Backend::open_read_write(&path).unwrap();
        let row = disk.list_snapshots().unwrap().remove(0);
        assert!(!row.name.is_empty() && !row.name.chars().any(char::is_control));
        if name.is_empty() || name.contains(&0) || name.starts_with(b"\\x{") {
            assert!(row.name.starts_with("\\x{"));
        }
        disk.create_snapshot("another").unwrap();
        disk.write_at(0, &[8; C]).unwrap();
        disk.apply_snapshot(&row.name).unwrap();
        check(&disk, &[7; C]);
        disk.delete_snapshot("another").unwrap();
        drop(disk);
        let saved = fs::read(&path).unwrap();
        let pos = long(&saved, 64) as usize + 64;
        assert_eq!(&saved[pos..pos + 1 + name.len()], &bytes[table + 64..]);
        let d = Qcow2Backend::open_read_write(&path).unwrap();
        d.apply_snapshot_by_id(&row.id).unwrap();
        d.delete_snapshot_by_id(&row.id).unwrap();
        assert!(d.list_snapshots().unwrap().is_empty());
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
#[test]
fn ambiguous_code_page_name_requires_id_before_mutation() {
    let gbk = b"\xd6\xd0\xce\xc4\xbf\xec\xd5\xd5";
    let Some(name) = fyrun_host::decode_ansi(gbk) else {
        return;
    };
    if name.chars().any(char::is_control) {
        return;
    }
    let dir = TempDir::new();
    let path = dir.0.join("ambiguous");
    create_qcow2(&path, 8192, 12, None).unwrap();
    let d = Qcow2Backend::open_read_write(&path).unwrap();
    d.write_at(0, &[1; C]).unwrap();
    let first = d.create_snapshot("12345678").unwrap();
    drop(d);
    let mut bytes = fs::read(&path).unwrap();
    let at = long(&bytes, 64) as usize + 65;
    bytes[at..at + 8].copy_from_slice(gbk);
    fs::write(&path, bytes).unwrap();
    let d = Qcow2Backend::open_read_write(&path).unwrap();
    d.write_at(0, &[2; C]).unwrap();
    let second = d.create_snapshot(&name).unwrap();
    drop(d);
    let d = Qcow2Backend::open_read_write(&path).unwrap();
    assert_eq!(d.list_snapshots().unwrap().len(), 2);
    let before = fs::read(&path).unwrap();
    for result in [d.apply_snapshot(&name), d.delete_snapshot(&name)] {
        assert!(result.unwrap_err().to_string().contains("--id"));
    }
    assert_eq!(fs::read(&path).unwrap(), before);
    d.apply_snapshot_by_id(&first.id).unwrap();
    check(&d, &[1; C]);
    d.delete_snapshot_by_id(&second.id).unwrap();
    d.delete_snapshot(&name).unwrap();
}

#[test]
fn repeated_snapshot_names_open_and_are_selected_by_id() {
    let dir = TempDir::new();
    let path = dir.0.join("repeated");
    create_qcow2(&path, 8192, 12, None).unwrap();
    let d = Qcow2Backend::open_read_write(&path).unwrap();
    d.write_at(0, &[1; C]).unwrap();
    let first = d.create_snapshot("same").unwrap();
    d.write_at(0, &[2; C]).unwrap();
    let second = d.create_snapshot("sama").unwrap();
    drop(d);
    // qemu-img snapshot -c allows two snapshots with one name.
    let mut bytes = fs::read(&path).unwrap();
    let at = bytes.windows(4).position(|w| w == b"sama").unwrap();
    bytes[at..at + 4].copy_from_slice(b"same");
    fs::write(&path, bytes).unwrap();
    let d = Qcow2Backend::open_read_write(&path).unwrap();
    assert_eq!(d.list_snapshots().unwrap().len(), 2);
    assert!(d.create_snapshot("same").is_err());
    assert!(
        d.apply_snapshot("same")
            .unwrap_err()
            .to_string()
            .contains("--id")
    );
    d.apply_snapshot_by_id(&first.id).unwrap();
    check(&d, &[1; C]);
    d.apply_snapshot_by_id(&second.id).unwrap();
    check(&d, &[2; C]);
    d.delete_snapshot_by_id(&first.id).unwrap();
    d.apply_snapshot("same").unwrap();
    check(&d, &[2; C]);
}
