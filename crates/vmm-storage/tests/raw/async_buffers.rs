use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use vmm_contracts::{NotifierHandle, VmmError};
use vmm_storage::{
    AsyncBlockBackend, AsyncBlockEngine, BlockBackend, BlockCaps, BlockOp, BlockRequest,
    BlockRequestId, BlockSegment, DiskFormat,
};

#[derive(Default)]
struct Probe {
    calls: Mutex<Vec<(u64, usize, usize)>>,
    flushes: AtomicUsize,
    fail_flush: AtomicBool,
}

impl BlockBackend for Probe {
    fn caps(&self) -> BlockCaps {
        BlockCaps {
            format: DiskFormat::RawSparse,
            capacity_bytes: 1 << 20,
            sector_size: 512,
            read_only: false,
            supports_trim: true,
            supports_flush: true,
        }
    }
    fn read_at(&self, at: u64, dst: &mut [u8]) -> Result<(), VmmError> {
        self.calls
            .lock()
            .unwrap()
            .push((at, dst.as_ptr() as usize, dst.len()));
        match at {
            512 => return Err(VmmError::Storage("injected read failure".into())),
            1024 => panic!("backend unwind"),
            _ => dst.fill(0x5b),
        }
        Ok(())
    }
    fn write_at(&self, at: u64, src: &[u8]) -> Result<(), VmmError> {
        self.calls
            .lock()
            .unwrap()
            .push((at, src.as_ptr() as usize, src.len()));
        assert!(src.iter().all(|&b| b == 0x5b));
        Ok(())
    }
    fn discard(&self, _: u64, _: u64) -> Result<(), VmmError> {
        Ok(())
    }
    fn flush(&self) -> Result<(), VmmError> {
        self.flushes.fetch_add(1, Ordering::SeqCst);
        if self.fail_flush.load(Ordering::SeqCst) {
            return Err(VmmError::Storage("injected flush failure".into()));
        }
        Ok(())
    }
}

#[test]
fn owned_buffer_reaches_backend_and_returns_without_copy_or_chunking() {
    let probe = Arc::new(Probe::default());
    let engine = AsyncBlockEngine::new(probe.clone(), 2).unwrap();
    let mut buf = vec![0; 131072 + 512];
    let ptr = buf.as_ptr() as usize;
    let n = buf.len();
    let mut out = vec![];
    for (i, op) in [BlockOp::Read, BlockOp::Write { fua: true }]
        .into_iter()
        .enumerate()
    {
        let id = BlockRequestId(i as u64);
        let rx = engine.submit_owned(id, 7, op, 0, &mut buf).unwrap();
        assert!(buf.is_empty());
        engine.drain().unwrap();
        assert_eq!(engine.poll_completions(&mut out), Ok(1));
        assert_eq!(out[i].id, id);
        assert_eq!(out[i].queue_id, 7);
        assert_eq!(out[i].status, Ok(n));
        buf = rx.try_recv().unwrap();
        assert_eq!(buf.as_ptr() as usize, ptr);
        assert!(buf.iter().all(|&b| b == 0x5b));
    }
    engine.shutdown(&mut out).unwrap();
    assert_eq!(out.len(), 2);
    assert_eq!(*probe.calls.lock().unwrap(), [(0, ptr, n); 2]);
    assert_eq!(probe.flushes.load(Ordering::SeqCst), 4);
    assert_eq!(Arc::strong_count(&probe), 1);
}

#[test]
fn pinned_segments_share_one_worker_scratch_across_chunks_and_requests() {
    let probe = Arc::new(Probe::default());
    let mut a = [0; 37];
    let mut b = vec![0; 65536 + 512 - 37];
    let engine = AsyncBlockEngine::new(probe.clone(), 1).unwrap();
    let mut out = vec![];
    for op in [BlockOp::Read, BlockOp::Write { fua: false }] {
        let req = BlockRequest {
            id: BlockRequestId(1),
            queue_id: 3,
            op,
            offset: 0,
            len: 65536 + 512,
            segments: vec![
                BlockSegment {
                    host_ptr: a.as_mut_ptr() as usize,
                    len: a.len(),
                },
                BlockSegment {
                    host_ptr: b.as_mut_ptr() as usize,
                    len: b.len(),
                },
            ],
        };
        // SAFETY: both allocations remain pinned and untouched until drain or engine drop.
        unsafe { engine.submit(req) }.unwrap();
        engine.drain().unwrap();
        assert_eq!(engine.poll_completions(&mut out), Ok(1));
        assert_eq!(out.last().unwrap().status, Ok(65536 + 512));
    }
    let calls = probe.calls.lock().unwrap();
    let ptr = calls[0].1;
    assert_ne!(ptr, a.as_ptr() as usize);
    assert_ne!(ptr, b.as_ptr() as usize);
    assert_eq!(
        *calls,
        [
            (0, ptr, 65536),
            (65536, ptr, 512),
            (0, ptr, 65536),
            (65536, ptr, 512)
        ]
    );
}

#[test]
fn shutdown_returns_every_completion_and_buffer_even_on_errors() {
    let probe = Arc::new(Probe::default());
    let engine = AsyncBlockEngine::new(probe.clone(), 1).unwrap();
    probe.fail_flush.store(true, Ordering::SeqCst);
    let mut returned = vec![];
    for i in 1..=3 {
        let mut buf = vec![0; 512];
        let ptr = buf.as_ptr() as usize;
        let rx = engine
            .submit_owned(BlockRequestId(i), 2, BlockOp::Read, i * 512, &mut buf)
            .unwrap();
        returned.push((ptr, rx));
    }
    let mut out = vec![];
    assert_eq!(
        engine.shutdown(&mut out),
        Err(VmmError::Storage("injected flush failure".into()))
    );
    assert_eq!(Arc::strong_count(&probe), 1);
    assert_eq!(out.len(), 3);
    for (i, (ptr, rx)) in returned.into_iter().enumerate() {
        let returned = rx.try_recv().unwrap();
        assert_eq!(returned.as_ptr() as usize, ptr);
        assert_eq!(out[i].id, BlockRequestId(i as u64 + 1));
    }
    assert_eq!(
        out[0].status,
        Err(VmmError::Storage("injected read failure".into()))
    );
    assert_eq!(
        out[1].status,
        Err(VmmError::Storage("block backend panicked".into()))
    );
    assert_eq!(out[2].status, Ok(512));
    assert_eq!(probe.flushes.load(Ordering::SeqCst), 1);
}

#[test]
fn rejected_owned_submissions_keep_buffer_and_relinquished_buffers_still_complete() {
    let engine = AsyncBlockEngine::new(Arc::new(Probe::default()), 2).unwrap();
    engine
        .set_completion_notifier(Some(NotifierHandle::Mock(8)))
        .unwrap();
    let mut buf = vec![3; 512];
    for (op, offset) in [
        (BlockOp::Flush, 0),
        (BlockOp::Discard, 0),
        (BlockOp::Read, 1),
    ] {
        assert!(
            engine
                .submit_owned(BlockRequestId(1), 0, op, offset, &mut buf)
                .is_err()
        );
        assert_eq!(buf, [3; 512]);
    }
    for i in 0..1024 {
        drop(
            engine
                .submit_owned(BlockRequestId(i), 0, BlockOp::Read, 0, &mut vec![0; 512])
                .unwrap(),
        );
    }
    assert!(
        engine
            .submit_owned(BlockRequestId(1024), 0, BlockOp::Read, 0, &mut buf)
            .is_err()
    );
    assert_eq!(buf, [3; 512]);
    engine.drain().unwrap();
    assert_eq!(engine.mock_signals(), Some((8, 1024)));
    let mut out = vec![];
    engine.shutdown(&mut out).unwrap();
    out.sort_by_key(|c| c.id.0);
    assert_eq!(out.len(), 1024);
    for (i, c) in out.iter().enumerate() {
        assert_eq!(c.id, BlockRequestId(i as u64));
        assert_eq!(c.status, Ok(512));
    }
}
