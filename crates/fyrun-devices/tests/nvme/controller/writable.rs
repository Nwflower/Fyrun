use super::*;

struct Writable(AtomicU32);

impl BlockBackend for Writable {
    fn caps(&self) -> BlockCaps {
        BlockCaps {
            format: DiskFormat::RawSparse,
            capacity_bytes: 8192,
            sector_size: 4096,
            read_only: false,
            supports_trim: false,
            supports_flush: true,
        }
    }
    fn read_at(&self, _: u64, _: &mut [u8]) -> Result<(), VmmError> {
        Err(VmmError::Storage("injected read error".into()))
    }
    fn write_at(&self, offset: u64, data: &[u8]) -> Result<(), VmmError> {
        assert_eq!(offset, 4096);
        assert_eq!(data, [[5; 2048], [7; 2048]].as_flattened());
        Ok(())
    }
    fn flush(&self) -> Result<(), VmmError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn discard(&self, _: u64, _: u64) -> Result<(), VmmError> {
        Err(VmmError::Unsupported("discard"))
    }
}

#[test]
fn write_gathers_pages_and_flushes_with_interrupts_disabled() {
    let disk = Arc::new(Writable(AtomicU32::new(0)));
    let mut g = Guest::with_backend(disk.clone(), None);
    g.run(0, command(5, 0, CQ[1], 0x30001, 1), 0);
    g.run(0, command(1, 0, SQ[1], 0x30001, 0x10001), 0);
    g.mem.write_gpa(Gpa(0x5800), &[5; 2048]).unwrap();
    g.mem.write_gpa(Gpa(0x8000), &[7; 2048]).unwrap();
    let mut write = command(1, 1, 0x5800, 1, 0);
    write[8] = 0x8000;
    g.submit(1, write);
    assert!(!g.pending());
    g.reap(1, 1, 0);
    assert_eq!(disk.0.load(Ordering::SeqCst), 1);
    g.submit(1, command(2, 1, 0x5000, 0, 0));
    g.reap(1, 2, 6);
}

#[derive(Default)]
struct Gate {
    entered: AtomicBool,
    release: std::sync::Mutex<bool>,
    cv: std::sync::Condvar,
}

impl Gate {
    fn wait_entered(&self) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !self.entered.load(Ordering::SeqCst) {
            assert!(std::time::Instant::now() < deadline, "gate not entered");
            std::thread::yield_now();
        }
    }
    fn enter_and_wait(&self) {
        self.entered.store(true, Ordering::SeqCst);
        let mut released = self.release.lock().unwrap();
        while !*released {
            released = self.cv.wait(released).unwrap();
        }
    }
    fn open(&self) {
        *self.release.lock().unwrap() = true;
        self.cv.notify_all();
    }
}

#[derive(Default)]
struct ShutdownBackend {
    events: std::sync::Mutex<Vec<&'static str>>,
    writes: AtomicU32,
    write_gate: Option<Arc<Gate>>,
    flush_gate: Option<Arc<Gate>>,
    fail_write: AtomicBool,
    fail_fua_flush: AtomicBool,
    fail_flush: AtomicBool,
    active_flushes: AtomicU32,
    max_active_flushes: AtomicU32,
}

impl BlockBackend for ShutdownBackend {
    fn caps(&self) -> BlockCaps {
        BlockCaps {
            format: DiskFormat::RawSparse,
            capacity_bytes: 8192,
            sector_size: 4096,
            read_only: false,
            supports_trim: false,
            supports_flush: true,
        }
    }
    fn read_at(&self, _: u64, _: &mut [u8]) -> Result<(), VmmError> {
        Ok(())
    }
    fn write_at(&self, _: u64, _: &[u8]) -> Result<(), VmmError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        self.events.lock().unwrap().push("write_enter");
        if let Some(gate) = &self.write_gate {
            gate.enter_and_wait();
        }
        self.events.lock().unwrap().push("write_exit");
        if self.fail_write.load(Ordering::SeqCst) {
            return Err(VmmError::Storage("injected write failure".into()));
        }
        Ok(())
    }
    fn flush(&self) -> Result<(), VmmError> {
        let now = self.active_flushes.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active_flushes.fetch_max(now, Ordering::SeqCst);
        self.events.lock().unwrap().push("flush_enter");
        if let Some(gate) = &self.flush_gate {
            gate.enter_and_wait();
        }
        self.events.lock().unwrap().push("flush_exit");
        self.active_flushes.fetch_sub(1, Ordering::SeqCst);
        if self.fail_fua_flush.swap(false, Ordering::SeqCst)
            || self.fail_flush.load(Ordering::SeqCst)
        {
            Err(VmmError::Storage("injected shutdown flush failure".into()))
        } else {
            Ok(())
        }
    }
    fn discard(&self, _: u64, _: u64) -> Result<(), VmmError> {
        Err(VmmError::Unsupported("discard"))
    }
}

fn enable_vwc(g: &mut Guest) {
    // Enable volatile write cache (feature 6 = 1) so writes do not inline flush.
    g.run(0, command(9, 0, 0, 6, 1), 0);
    g.run(0, command(5, 0, CQ[1], 0x30001, 1), 0);
    g.run(0, command(1, 0, SQ[1], 0x30001, 0x10001), 0);
}

#[test]
fn shutdown_waits_for_inflight_write_and_flush_without_blocking_mmio() {
    use fyrun_types::VmStateCodec;
    let write_gate = Arc::new(Gate::default());
    let flush_gate = Arc::new(Gate::default());
    let disk = Arc::new(ShutdownBackend {
        write_gate: Some(write_gate.clone()),
        flush_gate: Some(flush_gate.clone()),
        ..Default::default()
    });
    let mut g = Guest::with_backend(disk.clone(), None);
    enable_vwc(&mut g);
    let dev = &g.dev;
    // Queue a write on SQ1 without ringing the doorbell yet.
    let sqe = command(1, 1, 0x5000, 0, 0);
    let bytes: Vec<u8> = sqe.into_iter().flat_map(u32::to_le_bytes).collect();
    g.mem.write_gpa(Gpa(SQ[1].into()), &bytes).unwrap();
    let sqe2 = command(1, 1, 0x5000, 1, 0);
    let bytes2: Vec<u8> = sqe2.into_iter().flat_map(u32::to_le_bytes).collect();
    g.mem.write_gpa(Gpa((SQ[1] + 64).into()), &bytes2).unwrap();

    std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            assert_eq!(dev.mmio_write(0x1008, &1u32.to_le_bytes()), Handled);
        });
        write_gate.wait_entered();
        // Normal shutdown notification must return immediately with SHST = 01b.
        g.write(0x14, CC | (1 << 14));
        assert_eq!(g.read(0x1c), 5);
        // Snapshot save must refuse while shutdown is in progress.
        assert!(dev.check_save_ready().is_err());
        assert!(dev.quiesce().is_err());
        // Clearing CC.SHN mid-shutdown must not clear SHST = 01b.
        g.write(0x14, CC);
        assert_eq!(g.read(0x1c), 5);
        // Doorbelling a new command during shutdown must not fetch it.
        assert_eq!(dev.mmio_write(0x1008, &2u32.to_le_bytes()), Handled);
        assert_eq!(disk.writes.load(Ordering::SeqCst), 1);
        assert!(!flush_gate.entered.load(Ordering::SeqCst));

        write_gate.open();
        writer.join().unwrap();
        flush_gate.wait_entered();
        // Still occurring while flush is blocked.
        assert_eq!(g.read(0x1c), 5);
        assert!(dev.check_save_ready().is_err());

        flush_gate.open();
    });

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while g.read(0x1c) == 5 && std::time::Instant::now() < deadline {
        std::thread::yield_now();
    }
    assert_eq!(g.read(0x1c), 9);
    assert_eq!(disk.writes.load(Ordering::SeqCst), 1);
    assert_eq!(
        *disk.events.lock().unwrap(),
        vec!["write_enter", "write_exit", "flush_enter", "flush_exit"]
    );
    // Clearing CC.SHN after completion resets SHST back to 00b.
    g.write(0x14, CC);
    assert_eq!(g.read(0x1c), 1);
}

#[test]
fn shutdown_flush_failure_sets_cfs_and_never_reports_complete() {
    let disk = Arc::new(ShutdownBackend {
        fail_flush: AtomicBool::new(true),
        ..Default::default()
    });
    let mut g = Guest::with_backend(disk, None);
    enable_vwc(&mut g);
    // Abrupt shutdown (CC.SHN = 2).
    g.write(0x14, CC | (2 << 14));
    assert_eq!(g.read(0x1c), 5);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while g.read(0x1c) == 5 && std::time::Instant::now() < deadline {
        std::thread::yield_now();
    }
    assert_eq!(g.read(0x1c), 3); // RDY | CFS, never SHST_COMPLETE (bit 3).
}

#[test]
fn reset_during_shutdown_cancels_and_ignores_late_flush() {
    let flush_gate = Arc::new(Gate::default());
    let disk = Arc::new(ShutdownBackend {
        flush_gate: Some(flush_gate.clone()),
        fail_flush: AtomicBool::new(true),
        ..Default::default()
    });
    let mut g = Guest::with_backend(disk, None);
    enable_vwc(&mut g);
    g.write(0x14, CC | (1 << 14));
    flush_gate.wait_entered();
    assert_eq!(g.read(0x1c), 5);
    // Disable/reset while flush is blocked, then re-enable.
    g.write(0x14, 0);
    assert_eq!(g.read(0x1c), 0);
    g.write(0x14, CC);
    assert_eq!(g.read(0x1c), 1);
    // Release the stale failing flush; it must not corrupt the new epoch.
    flush_gate.open();
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert_eq!(g.read(0x1c), 1);
}

#[test]
fn shutdown_after_inflight_write_failure_sets_cfs_never_complete() {
    let gate = Arc::new(Gate::default());
    let disk = Arc::new(ShutdownBackend {
        write_gate: Some(gate.clone()),
        fail_write: AtomicBool::new(true),
        ..Default::default()
    });
    let mut g = Guest::with_backend(disk.clone(), None);
    enable_vwc(&mut g);
    let sqe = command(1, 1, 0x5000, 0, 0);
    g.mem
        .write_gpa(Gpa(SQ[1].into()), sqe.map(u32::to_le_bytes).as_flattened())
        .unwrap();
    std::thread::scope(|s| {
        let writer = s.spawn(|| g.write(0x1008, 1));
        gate.wait_entered();
        g.write(0x14, CC | (1 << 14));
        assert_eq!(g.read(0x1c), 5);
        gate.open();
        writer.join().unwrap();
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while g.read(0x1c) == 5 && std::time::Instant::now() < deadline {
        std::thread::yield_now();
    }
    let status = u16::from_le_bytes(g.bytes(CQ[1] + 14, 2).try_into().unwrap()) >> 1;
    assert_eq!(status, 6);
    assert_eq!(g.read(0x1c), 3); // RDY | CFS, never SHST_COMPLETE (bit 3).
}

#[test]
fn shutdown_after_inflight_fua_flush_failure_sets_cfs_never_complete() {
    let gate = Arc::new(Gate::default());
    let disk = Arc::new(ShutdownBackend {
        write_gate: Some(gate.clone()),
        fail_fua_flush: AtomicBool::new(true),
        ..Default::default()
    });
    let mut g = Guest::with_backend(disk.clone(), None);
    enable_vwc(&mut g);
    let mut sqe = command(1, 1, 0x5000, 0, 0);
    sqe[12] = 1 << 30; // FUA
    g.mem
        .write_gpa(Gpa(SQ[1].into()), sqe.map(u32::to_le_bytes).as_flattened())
        .unwrap();
    std::thread::scope(|s| {
        let writer = s.spawn(|| g.write(0x1008, 1));
        gate.wait_entered();
        g.write(0x14, CC | (1 << 14));
        assert_eq!(g.read(0x1c), 5);
        gate.open();
        writer.join().unwrap();
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while g.read(0x1c) == 5 && std::time::Instant::now() < deadline {
        std::thread::yield_now();
    }
    let status = u16::from_le_bytes(g.bytes(CQ[1] + 14, 2).try_into().unwrap()) >> 1;
    assert_eq!(status, 6);
    assert_eq!(g.read(0x1c), 3); // RDY | CFS, never SHST_COMPLETE (bit 3).
}

#[test]
fn four_rapid_shn_resets_serialize_on_one_worker_and_drop_reclaims() {
    let gate = Arc::new(Gate::default());
    let disk = Arc::new(ShutdownBackend {
        flush_gate: Some(gate.clone()),
        ..Default::default()
    });
    let g = Guest::with_backend(disk.clone(), None);
    for _ in 0..4 {
        g.write(0x14, CC | (1 << 14));
        gate.wait_entered();
        g.write(0x14, 0);
        g.write(0x14, CC);
    }
    std::thread::sleep(std::time::Duration::from_millis(20));
    assert_eq!(disk.max_active_flushes.load(Ordering::SeqCst), 1);
    assert_eq!(disk.events.lock().unwrap().len(), 1);
    // Releasing the gate lets drop() join the single worker cleanly.
    gate.open();
    drop(g);
    assert_eq!(Arc::strong_count(&disk), 1);
}

#[test]
fn shutdown_after_disable_vwc_flush_failure_sets_cfs_never_complete() {
    let gate = Arc::new(Gate::default());
    let disk = Arc::new(ShutdownBackend {
        flush_gate: Some(gate.clone()),
        fail_fua_flush: AtomicBool::new(true),
        ..Default::default()
    });
    let mut g = Guest::with_backend(disk.clone(), None);
    enable_vwc(&mut g);
    // Set Features FID=6 (Volatile Write Cache) = 0 while shutdown races in.
    let cmd = command(9, 0, 0, 6, 0);
    g.mem
        .write_gpa(
            Gpa((SQ[0] + 192).into()),
            cmd.map(u32::to_le_bytes).as_flattened(),
        )
        .unwrap();
    std::thread::scope(|s| {
        let writer = s.spawn(|| g.write(0x1000, 0));
        gate.wait_entered();
        g.write(0x14, CC | (1 << 14));
        gate.open();
        writer.join().unwrap();
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while g.read(0x1c) == 5 && std::time::Instant::now() < deadline {
        std::thread::yield_now();
    }
    let status = u16::from_le_bytes(g.bytes(CQ[0] + 48 + 14, 2).try_into().unwrap()) >> 1;
    assert_eq!(status, 6);
    assert_eq!(g.read(0x1c), 3); // RDY | CFS, never SHST_COMPLETE.
}

#[test]
fn drop_waits_for_immediate_accepted_shutdown_flush_never_skips() {
    for _ in 0..50 {
        let disk = Arc::new(ShutdownBackend::default());
        let g = Guest::with_backend(disk.clone(), None);
        g.write(0x14, CC | (1 << 14));
        drop(g);
        assert!(
            !disk.events.lock().unwrap().is_empty(),
            "accepted shutdown flush must execute before drop returns"
        );
    }
}

#[test]
fn finish_shutdown_waits_for_delayed_flush_and_returns_error() {
    let gate = Arc::new(Gate::default());
    let disk = Arc::new(ShutdownBackend {
        flush_gate: Some(gate.clone()),
        fail_flush: AtomicBool::new(true),
        ..Default::default()
    });
    let g = Guest::with_backend(disk.clone(), None);
    g.write(0x14, CC | (1 << 14));
    gate.wait_entered();
    let res = std::thread::scope(|s| {
        let releaser = s.spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(50));
            gate.open();
        });
        let err = g.dev.finish_shutdown();
        releaser.join().unwrap();
        err
    });
    assert!(res.is_err(), "expected shutdown flush failure, got {res:?}");
    assert!(disk.events.lock().unwrap().contains(&"flush_exit"));
}

#[test]
fn epoch_io_failed_survives_snapshot_restore_and_fails_shutdown() {
    use fyrun_types::VmStateCodec;
    let disk = Arc::new(ShutdownBackend {
        fail_write: AtomicBool::new(true),
        ..Default::default()
    });
    let mut g = Guest::with_backend(disk.clone(), None);
    enable_vwc(&mut g);
    g.submit(1, command(1, 1, 0x5000, 0, 0));
    g.reap(1, 1, 6);

    let mut saved = Vec::new();
    g.dev.quiesce().unwrap();
    g.dev.save_to(&mut saved).unwrap();
    g.dev
        .load_from(g.dev.state_version(), &mut saved.as_slice())
        .unwrap();
    g.dev.resume().unwrap();

    g.write(0x14, CC | (1 << 14));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while g.read(0x1c) == 5 && std::time::Instant::now() < deadline {
        std::thread::yield_now();
    }
    assert_eq!(g.read(0x1c), 3); // RDY | CFS, never SHST_COMPLETE.
    let err = g.dev.finish_shutdown().unwrap_err();
    assert!(
        err.to_string().contains("prior in-flight I/O error"),
        "unexpected error: {err}"
    );
}
