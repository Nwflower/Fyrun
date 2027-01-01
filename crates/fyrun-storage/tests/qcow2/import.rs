use crate::common::TempDir;
use fyrun_storage::{DiskFormat, vmdk::Image};
use std::fs;

#[path = "../common/vmdk.rs"]
mod fixture;

#[test]
fn descriptor_flat_and_sparse_import_with_footer() {
    let dir = TempDir::new();
    let descriptor = dir.0.join("disk.vmdk");
    let mut sparse = fixture::sparse(true);
    let header = sparse[..512].to_owned();
    sparse[56..64].fill(255);
    sparse.extend_from_slice(&header);
    sparse.extend_from_slice(&[0; 512]);
    fs::write(dir.0.join("grain.vmdk"), sparse).unwrap();
    fs::write(dir.0.join("flat file"), [[9; 512], [4; 512]].concat()).unwrap();
    fs::write(&descriptor,"# Disk DescriptorFile\nparentCID=ffffffff\nRW 1 FLAT \"flat file\" 1\nRDONLY 2 SPARSE \"grain.vmdk\"\n").unwrap();
    let image = Image::open(&descriptor).unwrap();
    assert_eq!(image.size(), 1536);
    assert_eq!(image.sources().len(), 3);
    let out = dir.0.join("out");
    image.convert(&out, DiskFormat::RawSparse, 16).unwrap();
    assert_eq!(
        fs::read(out).unwrap(),
        [[4; 512], [b'Z'; 512], [0; 512]].concat()
    );
}

#[test]
fn reject_bad_extent_paths_linked_clones_and_corrupt_grains() {
    let dir = TempDir::new();
    let root = dir.0.join("nested");
    fs::create_dir(&root).unwrap();
    let path = root.join("disk.vmdk");
    fs::write(dir.0.join("flat"), [3; 512]).unwrap();
    fs::write(root.join("flat"), [4; 512]).unwrap();
    for body in [
        "RW 1 FLAT \"../flat\" 0",
        "RW 1 FLAT \"flat\" 1",
        "RW 1 FLAT \"disk.vmdk\" 0",
        "RW 1 FLAT \"flat\" 18446744073709551615",
        "parentCID=00000000\nRW 1 FLAT \"flat\" 0",
        "RW 1 SPARSE \"flat\"",
    ] {
        fs::write(&path, format!("# Disk DescriptorFile\n{body}\n")).unwrap();
        assert!(Image::open(&path).is_err());
    }
    for i in [1024, 1536, 1544, 1548, 1561] {
        let mut b = fixture::sparse(true);
        b[i] ^= 8;
        fs::write(&path, b).unwrap();
        let image = Image::open(&path).unwrap();
        assert!(
            image
                .convert(&root.join(format!("out-{i}")), DiskFormat::RawSparse, 16)
                .is_err()
        );
    }
}
