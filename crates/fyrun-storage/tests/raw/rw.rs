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

#[test]
fn cross_process_dedicated_locks_cover_path_and_from_file() {
    const CHILD_ENV: &str = "FYRUN_LOCK_TEST_CHILD";
    if let Ok(mode) = std::env::var(CHILD_ENV) {
        let path = std::env::var("FYRUN_LOCK_TEST_PATH").unwrap();
        let res = match mode.as_str() {
            "rw" => RawImageBackend::open_read_write(&path, 512).map(drop),
            "ro" => RawImageBackend::open_read_only(&path, 512).map(drop),
            "from_file_rw" => {
                let f = fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&path)
                    .unwrap();
                RawImageBackend::from_file(f, 512, true).map(drop)
            }
            "from_file_ro" => {
                let f = fs::File::open(&path).unwrap();
                RawImageBackend::from_file(f, 512, false).map(drop)
            }
            "qcow_rw" => fyrun_storage::Qcow2Backend::open_read_write(&path).map(drop),
            other => panic!("unexpected mode {other}"),
        };
        if let Err(e) = res {
            eprintln!("{e}");
            std::process::exit(42);
        }
        return;
    }

    let dir = TempDir::new();
    let raw = dir.0.join("disk.raw");
    let link = dir.0.join("disk-link.raw");
    let qcow = dir.0.join("disk.qcow2");
    drop(RawImageBackend::create_sparse(&raw, 4096, 512).unwrap());
    fs::hard_link(&raw, &link).unwrap();
    fyrun_storage::create_qcow2(&qcow, 65536, 16, None).unwrap();

    let exe = std::env::current_exe().unwrap();
    let test_name = "raw::rw::cross_process_dedicated_locks_cover_path_and_from_file";
    let child = |mode: &str, path: &std::path::Path| {
        std::process::Command::new(&exe)
            .args(["--exact", test_name, "--nocapture"])
            .env(CHILD_ENV, mode)
            .env("FYRUN_LOCK_TEST_PATH", path)
            .output()
            .unwrap()
    };

    // Exclusive path write blocks second RW, RO, from_file RW, and hardlink RW.
    let w = RawImageBackend::open_read_write(&raw, 512).unwrap();
    for (mode, target) in [
        ("rw", &raw),
        ("ro", &raw),
        ("from_file_rw", &raw),
        ("from_file_ro", &raw),
        ("rw", &link),
    ] {
        let out = child(mode, target);
        assert_eq!(out.status.code(), Some(42), "mode={mode} target={target:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("cannot lock image"), "mode={mode} err={err}");
    }
    drop(w);
    assert!(child("rw", &raw).status.success());

    // from_file(RO) blocks path-open RW (unified sentinel lock protocol).
    let f = fs::File::open(&raw).unwrap();
    let r = RawImageBackend::from_file(f, 512, false).unwrap();
    assert_eq!(child("rw", &raw).status.code(), Some(42));
    assert!(child("ro", &raw).status.success());
    assert!(child("from_file_ro", &raw).status.success());
    drop(r);

    // from_file(RW) blocks second from_file(RW) in both same and child processes.
    let f1 = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&raw)
        .unwrap();
    let f2 = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&raw)
        .unwrap();
    let w1 = RawImageBackend::from_file(f1, 512, true).unwrap();
    assert!(RawImageBackend::from_file(f2, 512, true).is_err());
    assert_eq!(child("from_file_rw", &raw).status.code(), Some(42));
    drop(w1);

    // QCOW2 exclusive write lock blocks another process.
    let q = fyrun_storage::Qcow2Backend::open_read_write(&qcow).unwrap();
    let out = child("qcow_rw", &qcow);
    assert_eq!(out.status.code(), Some(42));
    assert!(String::from_utf8_lossy(&out.stderr).contains("cannot lock image"));
    drop(q);
    assert!(child("qcow_rw", &qcow).status.success());
}

#[test]
fn qcow2_create_layout_locks_image_during_init() {
    const CHILD_ENV: &str = "FYRUN_CREATE_LOCK_CHILD";
    if let Ok(path) = std::env::var(CHILD_ENV) {
        fyrun_storage::create_qcow2(&path, 64 << 30, 9, None).unwrap();
        return;
    }

    let dir = TempDir::new();
    let path = dir.0.join("init.qcow2");
    let exe = std::env::current_exe().unwrap();
    let test_name = "raw::rw::qcow2_create_layout_locks_image_during_init";
    let mut creator = std::process::Command::new(&exe)
        .args(["--exact", test_name, "--nocapture"])
        .env(CHILD_ENV, &path)
        .spawn()
        .unwrap();

    // Poll while creator is still running: as soon as the file appears, opening
    // it read-write via RAW must fail with a lock conflict until init completes.
    let mut saw_lock_conflict = false;
    loop {
        if path.exists() {
            match RawImageBackend::open_read_write(&path, 512) {
                Ok(w) => {
                    // `_lock` drops right after `create_layout` syncs the final
                    // header; any opener that gets in must observe the finalized
                    // QCOW2 magic, never a half-initialized file.
                    let mut magic = [0u8; 512];
                    w.read_at(0, &mut magic).unwrap();
                    assert_eq!(
                        &magic[..4],
                        b"QFI\xfb",
                        "RAW writer opened half-initialized QCOW2 before magic was written"
                    );
                    drop(w);
                    break;
                }
                Err(e) => {
                    let msg = e.to_string();
                    if msg.contains("cannot lock image") {
                        saw_lock_conflict = true;
                    }
                }
            }
        }
        if creator.try_wait().unwrap().is_some() {
            break;
        }
        std::thread::yield_now();
    }
    assert!(creator.wait().unwrap().success());
    assert!(
        saw_lock_conflict,
        "expected at least one lock conflict while creator held exclusive lock during init"
    );
    let report = fyrun_storage::Qcow2Backend::check(&path).unwrap();
    assert!(report.valid, "{report:?}");
}
