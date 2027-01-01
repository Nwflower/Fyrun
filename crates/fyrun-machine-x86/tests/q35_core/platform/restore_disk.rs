//! Lifecycle-based disk-binding snapshot tests for Q35 machines.
use super::*;
use fyrun_types::{BlockBackend, BlockCaps, DiskFormat, DiskLayerBinding};
use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering::SeqCst},
};

type Result<T> = std::result::Result<T, VmmError>;

fn new_vm() -> Machine {
    Machine::with_platform(
        topology(),
        Arc::new(MockHypervisorVm::default()),
        Boot::Ovmf {
            code: &[0xea; 4096],
            vars: &[0x11; 4096],
        },
        PlatformOptions {
            clock: Arc::new(Clock::default()),
            osk: Some(Osk::new([42; 64])),
            ..Default::default()
        },
    )
    .unwrap()
}

fn snapshot(m: &mut Machine) -> Vec<u8> {
    let mut data = Cursor::new(vec![]);
    m.save(&mut data).unwrap();
    data.into_inner()
}

fn strip_disk_bindings(snap: &[u8]) -> Vec<u8> {
    let header_len = u32::from_le_bytes(snap[8..12].try_into().unwrap()) as usize;
    let json = std::str::from_utf8(&snap[12..12 + header_len]).unwrap();
    let idx = json.find(",\"disk_bindings\":").unwrap();
    let new_header = format!("{}}}", &json[..idx]);
    let mut out = Vec::new();
    out.extend_from_slice(&snap[..8]);
    out.extend_from_slice(&(new_header.len() as u32).to_le_bytes());
    out.extend_from_slice(new_header.as_bytes());
    out.extend_from_slice(&snap[12 + header_len..]);
    out
}

#[test]
fn snapshot_binds_writable_raw_disk_generation_and_identity() {
    use fyrun_storage::RawImageBackend;
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.debug/tmp");
    let dir = fyrun_testkit::x86::OwnedTempDir::create(&root, "snap-v2-raw").unwrap();
    let path_a = dir.path().join("a.raw");
    let path_b = dir.path().join("b.raw");

    let disk_a = Arc::new(RawImageBackend::create_sparse(&path_a, 65536, 512).unwrap());
    disk_a.write_at(0, &[0x41; 512]).unwrap();
    disk_a.flush().unwrap();

    let gsi = fyrun_devices::pc::routing::slot_gsi(PciSlot::NvmeSystem, 0).unwrap();
    let mut m1 = new_vm();
    m1.attach_nvme(PciSlot::NvmeSystem, disk_a.clone(), gsi)
        .unwrap();
    m1.memory().write_gpa(Gpa(0x2000), &[0x11; 16]).unwrap();
    let saved = snapshot(&mut m1);

    // Normal suspend -> restore succeeds when disk is unchanged.
    m1.memory().write_gpa(Gpa(0x2000), &[0x22; 16]).unwrap();
    m1.restore(&mut Cursor::new(&saved)).unwrap();
    let mut buf = [0u8; 16];
    m1.memory().read_gpa(Gpa(0x2000), &mut buf).unwrap();
    assert_eq!(buf, [0x11; 16]);

    // Legacy snapshot without disk_bindings is rejected with actionable guidance.
    let legacy = strip_disk_bindings(&saved);
    let err = m1.restore(&mut Cursor::new(&legacy)).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("no disk binding metadata")
            && msg.contains("older")
            && msg.contains("cold")
            && !msg.to_lowercase().contains("delete")
            && !msg.to_lowercase().contains("remove"),
        "unexpected error: {msg}"
    );

    // Failed restore must NOT bump disk mtime, so the valid snapshot stays reusable.
    let mut bad = saved.clone();
    let last = bad.len() - 1;
    bad[last] ^= 0xff;
    let mtime_before = std::fs::metadata(&path_a).unwrap().modified().unwrap();
    assert!(m1.restore(&mut Cursor::new(&bad)).is_err());
    let mtime_after = std::fs::metadata(&path_a).unwrap().modified().unwrap();
    assert_eq!(mtime_before, mtime_after);
    m1.restore(&mut Cursor::new(&saved)).unwrap();

    // Resuming advances mtime before vCPUs start, rejecting reuse of the old snapshot.
    m1.resume().unwrap();
    m1.pause().unwrap();
    let err = m1.restore(&mut Cursor::new(&saved)).unwrap_err();
    assert!(
        err.to_string().contains("generation mismatch"),
        "unexpected error: {err}"
    );
    m1.close().unwrap();

    // Swapping to another file of identical capacity and bytes is rejected by identity.
    let disk_b = Arc::new(RawImageBackend::create_sparse(&path_b, 65536, 512).unwrap());
    disk_b.write_at(0, &[0x41; 512]).unwrap();
    disk_b.flush().unwrap();
    let mut m2 = new_vm();
    m2.attach_nvme(PciSlot::NvmeSystem, disk_b, gsi).unwrap();
    let err = m2.restore(&mut Cursor::new(&saved)).unwrap_err();
    assert!(
        err.to_string().contains("identity mismatch"),
        "unexpected error: {err}"
    );
    m2.close().unwrap();
}

#[test]
fn large_raw_snapshot_restores_in_fresh_process_and_rejects_after_resume() {
    use fyrun_storage::RawImageBackend;
    const CHILD_ENV: &str = "FYRUN_SNAP_V2_LARGE_RAW";
    if let Ok(mode) = std::env::var(CHILD_ENV) {
        let dir = std::path::PathBuf::from(std::env::var("FYRUN_SNAP_TEST_DIR").unwrap());
        let raw_path = dir.join("big.raw");
        let snap_path = dir.join("big.snap");
        let gsi = fyrun_devices::pc::routing::slot_gsi(PciSlot::NvmeSystem, 0).unwrap();
        if mode == "save" {
            let disk = Arc::new(RawImageBackend::create_sparse(&raw_path, 300 << 20, 512).unwrap());
            disk.write_at(0, &[0x44; 512]).unwrap();
            disk.flush().unwrap();
            let mut m = new_vm();
            m.attach_nvme(PciSlot::NvmeSystem, disk, gsi).unwrap();
            m.memory().write_gpa(Gpa(0x2000), &[0x6d; 16]).unwrap();
            std::fs::write(&snap_path, snapshot(&mut m)).unwrap();
            m.close().unwrap();
        } else {
            let disk = Arc::new(RawImageBackend::open_read_write(&raw_path, 512).unwrap());
            let mut m = new_vm();
            m.attach_nvme(PciSlot::NvmeSystem, disk, gsi).unwrap();
            let mut f = std::fs::File::open(&snap_path).unwrap();
            m.restore(&mut f).unwrap();
            let mut buf = [0u8; 16];
            m.memory().read_gpa(Gpa(0x2000), &mut buf).unwrap();
            assert_eq!(buf, [0x6d; 16]);
            m.resume().unwrap();
            m.pause().unwrap();
            m.close().unwrap();
        }
        return;
    }

    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.debug/tmp");
    let dir = fyrun_testkit::x86::OwnedTempDir::create(&root, "snap-v2-big-raw").unwrap();
    let exe = std::env::current_exe().unwrap();
    let test_name = "q35_core::platform::restore_disk::large_raw_snapshot_restores_in_fresh_process_and_rejects_after_resume";
    for mode in ["save", "restore"] {
        let status = std::process::Command::new(&exe)
            .args(["--exact", test_name, "--nocapture"])
            .env(CHILD_ENV, mode)
            .env("FYRUN_SNAP_TEST_DIR", dir.path())
            .status()
            .unwrap();
        assert!(status.success(), "child mode={mode} failed: {status}");
    }

    // Because child resumed after restore, reusing the old snapshot must be rejected.
    let raw_path = dir.path().join("big.raw");
    let snap_path = dir.path().join("big.snap");
    let disk = Arc::new(RawImageBackend::open_read_write(&raw_path, 512).unwrap());
    let gsi = fyrun_devices::pc::routing::slot_gsi(PciSlot::NvmeSystem, 0).unwrap();
    let mut m = new_vm();
    m.attach_nvme(PciSlot::NvmeSystem, disk, gsi).unwrap();
    let mut f = std::fs::File::open(&snap_path).unwrap();
    let err = m.restore(&mut f).unwrap_err();
    assert!(
        err.to_string().contains("generation mismatch"),
        "unexpected error: {err}"
    );
    m.close().unwrap();
}

#[test]
fn large_qcow2_chain_restores_in_fresh_process_and_rejects_backing_change() {
    use fyrun_storage::{Qcow2Backend, RawImageBackend, create_qcow2};
    const CHILD_ENV: &str = "FYRUN_SNAP_V2_QCOW2_CHAIN";
    if let Ok(mode) = std::env::var(CHILD_ENV) {
        let dir = std::path::PathBuf::from(std::env::var("FYRUN_SNAP_TEST_DIR").unwrap());
        let base_path = dir.join("base.raw");
        let mid_path = dir.join("mid.qcow2");
        let top_path = dir.join("top.qcow2");
        let snap_path = dir.join("chain.snap");
        let gsi = fyrun_devices::pc::routing::slot_gsi(PciSlot::NvmeSystem, 0).unwrap();
        if mode == "save" {
            let base = RawImageBackend::create_sparse(&base_path, 300 << 20, 512).unwrap();
            base.write_at(0, &[0x12; 512]).unwrap();
            base.flush().unwrap();
            drop(base);
            create_qcow2(
                &mid_path,
                300 << 20,
                16,
                Some(std::path::Path::new("base.raw")),
            )
            .unwrap();
            create_qcow2(
                &top_path,
                300 << 20,
                16,
                Some(std::path::Path::new("mid.qcow2")),
            )
            .unwrap();
            let top = Arc::new(Qcow2Backend::open_read_write(&top_path).unwrap());
            top.write_at(1 << 20, &[0x34; 512]).unwrap();
            top.flush().unwrap();
            let mut m = new_vm();
            m.attach_nvme(PciSlot::NvmeSystem, top, gsi).unwrap();
            m.memory().write_gpa(Gpa(0x2000), &[0x7a; 16]).unwrap();
            std::fs::write(&snap_path, snapshot(&mut m)).unwrap();
            m.close().unwrap();
        } else {
            let top = Arc::new(Qcow2Backend::open_read_write(&top_path).unwrap());
            let mut m = new_vm();
            m.attach_nvme(PciSlot::NvmeSystem, top, gsi).unwrap();
            let mut f = std::fs::File::open(&snap_path).unwrap();
            m.restore(&mut f).unwrap();
            let mut buf = [0u8; 16];
            m.memory().read_gpa(Gpa(0x2000), &mut buf).unwrap();
            assert_eq!(buf, [0x7a; 16]);
            m.close().unwrap();
        }
        return;
    }

    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.debug/tmp");
    let dir = fyrun_testkit::x86::OwnedTempDir::create(&root, "snap-v2-qcow2-chain").unwrap();
    let exe = std::env::current_exe().unwrap();
    let test_name = "q35_core::platform::restore_disk::large_qcow2_chain_restores_in_fresh_process_and_rejects_backing_change";
    for mode in ["save", "restore"] {
        let status = std::process::Command::new(&exe)
            .args(["--exact", test_name, "--nocapture"])
            .env(CHILD_ENV, mode)
            .env("FYRUN_SNAP_TEST_DIR", dir.path())
            .status()
            .unwrap();
        assert!(status.success(), "child mode={mode} failed: {status}");
    }

    let base_path = dir.path().join("base.raw");
    let top_path = dir.path().join("top.qcow2");
    let snap_path = dir.path().join("chain.snap");
    let base = RawImageBackend::open_read_write(&base_path, 512).unwrap();
    base.bump_modified_before_run().unwrap();
    base.write_at(8 << 20, &[0x9c; 512]).unwrap();
    base.flush().unwrap();
    drop(base);
    let top = Arc::new(Qcow2Backend::open_read_write(&top_path).unwrap());
    let gsi = fyrun_devices::pc::routing::slot_gsi(PciSlot::NvmeSystem, 0).unwrap();
    let mut m = new_vm();
    m.attach_nvme(PciSlot::NvmeSystem, top, gsi).unwrap();
    let mut f = std::fs::File::open(&snap_path).unwrap();
    let err = m.restore(&mut f).unwrap_err();
    assert!(
        err.to_string().contains("backing layer 2")
            && err.to_string().contains("generation mismatch"),
        "unexpected error: {err}"
    );
    m.close().unwrap();
}

#[test]
fn unsupported_writable_backend_rejected_on_save_and_restore() {
    struct NoBindingDisk;
    impl BlockBackend for NoBindingDisk {
        fn caps(&self) -> BlockCaps {
            BlockCaps {
                format: DiskFormat::RawSparse,
                capacity_bytes: 4096,
                sector_size: 512,
                read_only: false,
                supports_flush: true,
                supports_trim: false,
            }
        }
        fn read_at(&self, _: u64, buf: &mut [u8]) -> Result<()> {
            buf.fill(0);
            Ok(())
        }
        fn write_at(&self, _: u64, _: &[u8]) -> Result<()> {
            Ok(())
        }
        fn flush(&self) -> Result<()> {
            Ok(())
        }
        fn discard(&self, _: u64, _: u64) -> Result<()> {
            Ok(())
        }
    }

    let gsi = fyrun_devices::pc::routing::slot_gsi(PciSlot::NvmeSystem, 0).unwrap();
    let mut m = new_vm();
    m.attach_nvme(PciSlot::NvmeSystem, Arc::new(NoBindingDisk), gsi)
        .unwrap();
    let save_err = m.save(&mut Cursor::new(vec![])).unwrap_err();
    assert!(
        save_err.to_string().contains("reliable snapshot binding"),
        "unexpected save error: {save_err}"
    );
    let restore_err = m.restore(&mut Cursor::new(vec![])).unwrap_err();
    assert!(
        restore_err
            .to_string()
            .contains("reliable snapshot binding"),
        "unexpected restore error: {restore_err}"
    );
    m.close().unwrap();
}

#[test]
fn save_during_nvme_shutdown_rejects_without_blocking_on_flush() {
    use std::sync::mpsc;
    struct BlockingFlushDisk {
        entered: mpsc::Sender<()>,
        release: Mutex<Option<mpsc::Receiver<()>>>,
        flushes: AtomicUsize,
    }
    impl BlockBackend for BlockingFlushDisk {
        fn caps(&self) -> BlockCaps {
            BlockCaps {
                format: DiskFormat::RawSparse,
                capacity_bytes: 4096,
                sector_size: 512,
                read_only: false,
                supports_flush: true,
                supports_trim: false,
            }
        }
        fn read_at(&self, _: u64, buf: &mut [u8]) -> Result<()> {
            buf.fill(0);
            Ok(())
        }
        fn write_at(&self, _: u64, _: &[u8]) -> Result<()> {
            Ok(())
        }
        fn flush(&self) -> Result<()> {
            let n = self.flushes.fetch_add(1, SeqCst);
            if n == 0 {
                let _ = self.entered.send(());
                if let Some(rx) = self.release.lock().unwrap().take() {
                    let _ = rx.recv_timeout(std::time::Duration::from_secs(5));
                }
            }
            Ok(())
        }
        fn discard(&self, _: u64, _: u64) -> Result<()> {
            Ok(())
        }
        fn snapshot_binding(&self) -> Result<Option<Vec<DiskLayerBinding>>> {
            Ok(Some(vec![DiskLayerBinding {
                format: DiskFormat::RawSparse,
                file_identity: (u64::MAX, 1),
                physical_bytes: 4096,
                modified_secs: 0,
                modified_nanos: 0,
            }]))
        }
    }

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let disk = Arc::new(BlockingFlushDisk {
        entered: entered_tx,
        release: Mutex::new(Some(release_rx)),
        flushes: AtomicUsize::new(0),
    });
    let gsi = fyrun_devices::pc::routing::slot_gsi(PciSlot::NvmeSystem, 0).unwrap();
    let mut m = new_vm();
    m.attach_nvme(PciSlot::NvmeSystem, disk.clone(), gsi)
        .unwrap();
    let cfg = 0xe000_0000 + ((PciSlot::NvmeSystem as u64) << 15);
    let bar = 0xc100_0000u32;
    mmio(&m, cfg + 16, bar);
    mmio(&m, cfg + 4, 6);
    mmio(&m, u64::from(bar) + 0x24, 0x0001_0001);
    mmio(&m, u64::from(bar) + 0x28, 0x1000);
    mmio(&m, u64::from(bar) + 0x2c, 0);
    mmio(&m, u64::from(bar) + 0x30, 0x2000);
    mmio(&m, u64::from(bar) + 0x34, 0);
    mmio(&m, u64::from(bar) + 0x14, 0x0046_0001);
    mmio(&m, u64::from(bar) + 0x14, 0x0046_4001);
    entered_rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .expect("NVMe shutdown worker must enter flush");

    let err = m.save(&mut Cursor::new(vec![])).unwrap_err();
    assert!(
        err.to_string().contains("NVMe shutdown in progress"),
        "unexpected error: {err}"
    );
    assert_eq!(disk.flushes.load(SeqCst), 1);

    let _ = release_tx.send(());
    m.close().unwrap();
}

#[test]
fn restore_rejects_raw_write_and_qcow2_apply_snapshot_during_read() {
    use fyrun_storage::{Qcow2Backend, RawImageBackend, create_qcow2};
    use std::io::{Read, Seek, SeekFrom};

    struct MutateReader<F: FnOnce()> {
        inner: Cursor<Vec<u8>>,
        mutate: Option<F>,
    }
    impl<F: FnOnce()> Read for MutateReader<F> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if let Some(f) = self.mutate.take() {
                f();
            }
            self.inner.read(buf)
        }
    }
    impl<F: FnOnce()> Seek for MutateReader<F> {
        fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
            self.inner.seek(pos)
        }
    }

    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.debug/tmp");
    let dir = fyrun_testkit::x86::OwnedTempDir::create(&root, "snap-v2-precommit").unwrap();
    let gsi = fyrun_devices::pc::routing::slot_gsi(PciSlot::NvmeSystem, 0).unwrap();

    // Case 1: RAW write during snapshot read.
    let raw_path = dir.path().join("r.raw");
    let raw = Arc::new(RawImageBackend::create_sparse(&raw_path, 65536, 512).unwrap());
    raw.write_at(0, &[1; 512]).unwrap();
    raw.flush().unwrap();
    let mut m = new_vm();
    m.attach_nvme(PciSlot::NvmeSystem, raw.clone(), gsi)
        .unwrap();
    m.memory().write_gpa(Gpa(0x2000), &[0x42; 16]).unwrap();
    let saved = snapshot(&mut m);
    m.memory().write_gpa(Gpa(0x2000), &[0x11; 16]).unwrap();
    let r2 = raw.clone();
    let mut reader = MutateReader {
        inner: Cursor::new(saved),
        mutate: Some(move || {
            r2.bump_modified_before_run().unwrap();
            r2.write_at(0, &[7; 512]).unwrap();
            r2.flush().unwrap();
        }),
    };
    let err = m.restore(&mut reader).unwrap_err();
    assert!(
        err.to_string().contains("changed during restore"),
        "unexpected RAW error: {err}"
    );
    let mut ram = [0u8; 16];
    m.memory().read_gpa(Gpa(0x2000), &mut ram).unwrap();
    assert_eq!(ram, [0x11; 16]);
    assert!(m.resume().is_err());
    m.close().unwrap();

    // Case 2: QCOW2 apply_snapshot during snapshot read.
    let q_path = dir.path().join("q.qcow2");
    create_qcow2(&q_path, 8 << 20, 16, None).unwrap();
    let q = Arc::new(Qcow2Backend::open_read_write(&q_path).unwrap());
    q.write_at(0, &[1; 512]).unwrap();
    q.create_snapshot("old").unwrap();
    q.write_at(0, &[2; 512]).unwrap();
    let mut m = new_vm();
    m.attach_nvme(PciSlot::NvmeSystem, q.clone(), gsi).unwrap();
    m.memory().write_gpa(Gpa(0x2000), &[0x42; 16]).unwrap();
    let saved = snapshot(&mut m);
    m.memory().write_gpa(Gpa(0x2000), &[0x11; 16]).unwrap();
    let q2 = q.clone();
    let mut reader = MutateReader {
        inner: Cursor::new(saved),
        mutate: Some(move || {
            q2.apply_snapshot("old").unwrap();
        }),
    };
    let err = m.restore(&mut reader).unwrap_err();
    assert!(
        err.to_string().contains("changed during restore"),
        "unexpected QCOW2 error: {err}"
    );
    m.memory().read_gpa(Gpa(0x2000), &mut ram).unwrap();
    assert_eq!(ram, [0x11; 16]);
    assert!(m.resume().is_err());
    m.close().unwrap();
}
