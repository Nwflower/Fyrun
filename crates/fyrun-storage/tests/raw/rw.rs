use crate::common::TempDir;
use fyrun_storage::{BlockBackend, RawImageBackend};
use std::{fs, sync::Barrier, thread};

#[test]
fn sparse_raw_trim_and_reopen() {
    let dir = TempDir::new();
    let path = dir.0.join("disk.raw");
    let disk = RawImageBackend::create_sparse(&path, 256 * 1024, 512).unwrap();
    assert!(disk.caps().supports_trim && !disk.caps().read_only);
    let mut expected = vec![0; 256 * 1024];
    expected[512..200 * 1024].fill(42);
    disk.write_at(512, &expected[512..200 * 1024]).unwrap();
    disk.flush().unwrap();
    assert!(RawImageBackend::create_sparse(&path, 4096, 512).is_err());
    assert!(disk.write_at(1, &[1; 512]).is_err());
    assert!(disk.discard(u64::MAX - 511, 512).is_err());
    assert!(disk.discard(0, 511).is_err());
    disk.discard(1536, 131072).unwrap();
    expected[1536..1536 + 131072].fill(0);
    disk.flush().unwrap();
    drop(disk);
    let disk = RawImageBackend::open_read_write(&path, 4096).unwrap();
    assert!(disk.write_at(512, &[2; 4096]).is_err());
    disk.write_at(0, &[7; 4096]).unwrap();
    expected[..4096].fill(7);
    disk.flush().unwrap();
    assert_eq!(fs::read(path).unwrap(), expected);
}

#[test]
fn simultaneous_positional_workers_use_the_same_file_after_rename() {
    let dir = TempDir::new();
    let path = dir.0.join("image");
    let moved = dir.0.join("moved");
    let disk = RawImageBackend::create_sparse(&path, 4 * 32 * 4096, 512).unwrap();
    fs::rename(&path, &moved).unwrap();
    fs::write(&path, b"replacement").unwrap();
    let barrier = Barrier::new(4);
    thread::scope(|scope| {
        for id in 0..4 {
            let disk = &disk;
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                for i in 0..32 {
                    let slot = i * 4 + id;
                    let data = [slot as u8 + 1; 4096];
                    disk.write_at(slot * 4096, &data).unwrap();
                    let mut buf = [0; 4096];
                    disk.read_at(slot * 4096, &mut buf).unwrap();
                    assert_eq!(buf, data);
                }
            });
        }
    });
    disk.flush().unwrap();
    assert_eq!(fs::read(path).unwrap(), b"replacement");
    for (i, bytes) in fs::read(moved)
        .unwrap()
        .as_chunks::<4096>()
        .0
        .iter()
        .enumerate()
    {
        assert_eq!(bytes, &[i as u8 + 1; 4096]);
    }
}

#[test]
fn regular_file_geometry_rejects_empty_directory_and_misaligned_sizes() {
    let tmp = TempDir::new();
    assert!(RawImageBackend::open_read_only(&tmp.0, 512).is_err());
    let path = tmp.0.join("image");
    for size in [0, 1, 511, 512, 513, 8192] {
        fs::write(&path, vec![0; size]).unwrap();
        let result = RawImageBackend::open_read_only(&path, 512);
        if size == 512 || size == 8192 {
            assert_eq!(result.unwrap().caps().capacity_bytes, size as u64);
        } else {
            assert!(result.is_err());
        }
    }
}
