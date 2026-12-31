use crate::common::TempDir;
use fyrun_storage::{
    AsyncBlockEngine, AsyncIoDriverKind, BlockOp, BlockRequestId, MemoryImageBackend,
    RawImageBackend,
};
use std::{fs::File, sync::Arc};

fn driver(engine: &AsyncBlockEngine) {
    #[cfg(windows)]
    assert_eq!(engine.driver_kind(), AsyncIoDriverKind::WindowsIocp);
    #[cfg(target_os = "linux")]
    {
        eprintln!("RAW driver {:?}", engine.driver_kind());
        if std::env::var_os("REIMS_REQUIRE_IO_URING").is_some() {
            assert_eq!(engine.driver_kind(), AsyncIoDriverKind::LinuxIoUring);
        } else {
            assert!(matches!(
                engine.driver_kind(),
                AsyncIoDriverKind::LinuxIoUring | AsyncIoDriverKind::ThreadPoolFallback
            ));
        }
    }
}

#[test]
fn native_owned_multiqueue_barrier_and_high_offsets() {
    let dir = TempDir::new();
    let base = 1u64 << 32;
    let disk = RawImageBackend::create_sparse(dir.0.join("raw"), base + 128 * 4096, 512).unwrap();
    let engine = AsyncBlockEngine::new(Arc::new(disk), 4).unwrap();
    driver(&engine);
    let submit = |read: bool| {
        std::thread::scope(|scope| {
            let mut workers = Vec::new();
            for queue in 0u16..4 {
                let engine = &engine;
                workers.push(scope.spawn(move || {
                    let mut returned = Vec::new();
                    for i in 0..32 {
                        let n = u64::from(queue) * 32 + i;
                        let mut bytes = vec![if read { 0 } else { n as u8 + 1 }; 4096];
                        let ptr = bytes.as_ptr() as usize;
                        let op = if read {
                            BlockOp::Read
                        } else {
                            BlockOp::Write { fua: i == 0 }
                        };
                        let rx = engine
                            .submit_owned(BlockRequestId(n), queue, op, base + n * 4096, &mut bytes)
                            .unwrap();
                        assert!(bytes.is_empty());
                        returned.push((n, ptr, rx));
                    }
                    returned
                }));
            }
            workers
                .into_iter()
                .flat_map(|w| w.join().unwrap())
                .collect::<Vec<_>>()
        })
    };
    let writes = submit(false);
    engine.submit_flush(BlockRequestId(999), 2).unwrap();
    let reads = submit(true);
    let mut out = vec![];
    engine.shutdown(&mut out).unwrap();
    assert_eq!(out.len(), 257);
    assert_eq!(out[128].id, BlockRequestId(999));
    assert_eq!(out[128].status, Ok(0));
    out[..128].sort_by_key(|c| c.id.0);
    out[129..].sort_by_key(|c| c.id.0);
    for group in [&out[..128], &out[129..]] {
        for (i, c) in group.iter().enumerate() {
            assert_eq!(
                (c.queue_id, c.id.0, c.status.clone()),
                ((i / 32) as u16, i as u64, Ok(4096))
            );
        }
    }
    for (n, ptr, rx) in writes.into_iter().chain(reads) {
        let buf = rx.recv().unwrap();
        assert_eq!(buf.as_ptr() as usize, ptr);
        assert_eq!(buf, vec![n as u8 + 1; 4096]);
    }
    let file = File::open(dir.0.join("raw")).unwrap();
    let mut low = [9; 512];
    std::io::Read::read_exact(&mut &file, &mut low).unwrap();
    assert_eq!(low, [0; 512]);
}

#[test]
fn cancel_and_shutdown_return_every_buffer_once() {
    let dir = TempDir::new();
    let disk = RawImageBackend::create_sparse(dir.0.join("cancel"), 1 << 20, 512).unwrap();
    let engine = AsyncBlockEngine::new(Arc::new(disk), 1).unwrap();
    driver(&engine);
    let mut receivers = Vec::new();
    for i in 0..256 {
        receivers.push(
            engine
                .submit_owned(BlockRequestId(i), 0, BlockOp::Read, 0, &mut vec![7; 131072])
                .unwrap(),
        );
    }
    engine.cancel().unwrap();
    let mut rejected = vec![9; 512];
    assert!(
        engine
            .submit_owned(BlockRequestId(300), 0, BlockOp::Read, 0, &mut rejected)
            .is_err()
    );
    assert_eq!(rejected, [9; 512]);
    let mut out = Vec::new();
    engine.shutdown(&mut out).unwrap();
    out.sort_by_key(|c| c.id.0);
    assert_eq!(out.len(), receivers.len());
    for (i, (c, rx)) in out.iter().zip(receivers).enumerate() {
        assert_eq!(c.id, BlockRequestId(i as u64));
        let bytes = rx.recv().unwrap();
        assert_eq!(bytes.len(), 131072);
        if let Ok(n) = c.status {
            assert_eq!(n, bytes.len());
            assert!(bytes.iter().all(|&b| b == 0));
        }
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn truncated_file_fails_and_non_file_reports_fallback() {
    let dir = TempDir::new();
    let file = File::create_new(dir.0.join("truncate")).unwrap();
    file.set_len(4096).unwrap();
    let disk = RawImageBackend::from_file(file.try_clone().unwrap(), 512, true).unwrap();
    let engine = AsyncBlockEngine::new(Arc::new(disk), 2).unwrap();
    driver(&engine);
    file.set_len(512).unwrap();
    let rx = engine
        .submit_owned(BlockRequestId(1), 1, BlockOp::Read, 512, &mut vec![3; 512])
        .unwrap();
    let mut out = Vec::new();
    engine.shutdown(&mut out).unwrap();
    assert_eq!(rx.recv().unwrap().len(), 512);
    assert_eq!(out.len(), 1);
    assert!(out[0].status.is_err());
    let memory = MemoryImageBackend::new(vec![0; 512]).unwrap();
    assert_eq!(
        AsyncBlockEngine::new(Arc::new(memory), 1)
            .unwrap()
            .driver_kind(),
        AsyncIoDriverKind::ThreadPoolFallback
    );
}
