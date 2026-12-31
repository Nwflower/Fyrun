use crate::common::TempDir;
use fyrun_host::{HostEvent, WaitOutcome};
use fyrun_storage::{
    AsyncBlockBackend, AsyncBlockEngine, BlockBackend, BlockCaps, BlockOp, BlockRequest,
    BlockRequestId, BlockSegment, RawImageBackend,
};
use fyrun_types::{NotifierHandle, VmmError};
use std::{
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};

fn request(id: u64, op: BlockOp, len: u64, parts: &mut [&mut [u8]]) -> BlockRequest {
    BlockRequest {
        id: BlockRequestId(id),
        queue_id: 7,
        op,
        offset: 0,
        len,
        segments: parts
            .iter_mut()
            .map(|p| BlockSegment {
                host_ptr: p.as_mut_ptr() as usize,
                len: p.len(),
            })
            .collect(),
    }
}

#[test]
fn live_os_event_scatter_gather_fua_flush_trim() {
    let dir = TempDir::new();
    let path = dir.0.join("async");
    let n = 65536 + 512;
    let backend = Arc::new(RawImageBackend::create_sparse(&path, n, 512).unwrap());
    let mut data: Vec<_> = (0..n).map(|i| (i % 251) as u8).collect();
    let mut result = vec![77; n as usize];
    let event = HostEvent::new().unwrap();
    let engine = AsyncBlockEngine::new(backend, 2).unwrap();
    engine
        .set_completion_notifier(Some(event.notifier_handle()))
        .unwrap();
    assert_eq!(event.try_wait().unwrap(), WaitOutcome::TimedOut);
    let run = |req: BlockRequest| {
        let id = req.id;
        let len = req.len;
        // SAFETY: each request references only pinned allocations above, untouched until completion.
        unsafe { engine.submit(req) }.unwrap();
        assert_eq!(
            event.wait_timeout(Duration::from_secs(5)).unwrap(),
            WaitOutcome::Signaled
        );
        let mut out = vec![];
        assert_eq!(engine.poll_completions(&mut out).unwrap(), 1);
        assert_eq!((out[0].queue_id, out[0].id), (7, id));
        assert_eq!(out[0].status, Ok(len as usize));
    };
    let (a, rest) = data.split_at_mut(37);
    let (b, c) = rest.split_at_mut(65537);
    run(request(1, BlockOp::Write { fua: true }, n, &mut [a, b, c]));
    assert_eq!(std::fs::read(&path).unwrap(), data);
    run(request(2, BlockOp::Flush, 0, &mut []));
    let (a, b) = result.split_at_mut(65535);
    run(request(3, BlockOp::Read, n, &mut [a, b]));
    assert_eq!(result, data);
    run(request(4, BlockOp::Discard, n, &mut []));
    run(request(5, BlockOp::Read, n, &mut [&mut result]));
    assert!(result.iter().all(|&b| b == 0));
    engine
        .set_completion_notifier(Some(NotifierHandle::Mock(99)))
        .unwrap();
    run_mock(&engine);
    assert_eq!(engine.mock_signals(), Some((99, 1)));
    assert_eq!(event.try_wait().unwrap(), WaitOutcome::TimedOut);
}

fn run_mock(engine: &AsyncBlockEngine) {
    // SAFETY: no guest buffers in a flush.
    unsafe { engine.submit(request(6, BlockOp::Flush, 0, &mut [])) }.unwrap();
    engine.drain().unwrap();
}

#[test]
fn full_queue_includes_unpolled_results_and_drop_joins() {
    let dir = TempDir::new();
    let disk =
        Arc::new(RawImageBackend::create_sparse(dir.0.join("backpressure"), 512, 512).unwrap());
    let mut sector = [55; 512];
    let engine = AsyncBlockEngine::new(disk.clone(), 2).unwrap();
    let write = request(1, BlockOp::Write { fua: false }, 512, &mut [&mut sector]);
    for id in 0..1024 {
        let mut req = write.clone();
        req.id = BlockRequestId(id);
        // SAFETY: workers only read immutable pinned sector through drain.
        unsafe { engine.submit(req) }.unwrap();
    }
    engine.drain().unwrap();
    // SAFETY: the pinned sector also outlives engine destruction.
    assert!(unsafe { engine.submit(write) }.is_err());
    let mut out = vec![];
    assert_eq!(engine.poll_completions(&mut out), Ok(1024));
    assert!(out.iter().all(|c| c.status == Ok(512)));
    // SAFETY: discard carries no guest buffers.
    unsafe { engine.submit(request(1025, BlockOp::Discard, 512, &mut [])) }.unwrap();
    drop(engine);
    assert_eq!(Arc::strong_count(&disk), 1);
    disk.read_at(0, &mut sector).unwrap();
    assert_eq!(sector, [0; 512]);
}

struct Paused {
    disk: RawImageBackend,
    entered: mpsc::Sender<u64>,
    wake: Mutex<mpsc::Receiver<()>>,
}

impl BlockBackend for Paused {
    fn caps(&self) -> BlockCaps {
        self.disk.caps()
    }
    fn read_at(&self, at: u64, b: &mut [u8]) -> Result<(), VmmError> {
        self.disk.read_at(at, b)
    }
    fn write_at(&self, at: u64, b: &[u8]) -> Result<(), VmmError> {
        self.entered.send(at).unwrap();
        self.wake
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        self.disk.write_at(at, b)
    }
    fn discard(&self, at: u64, len: u64) -> Result<(), VmmError> {
        self.disk.discard(at, len)
    }
    fn flush(&self) -> Result<(), VmmError> {
        self.entered.send(u64::MAX).unwrap();
        self.disk.flush()
    }
}

#[test]
fn two_writes_enter_before_release_and_flush_orders_both_sides() {
    let dir = TempDir::new();
    let (tx, rx) = mpsc::channel();
    let (wake, gate) = mpsc::channel();
    let mut first = [4; 512];
    let mut second = [9; 512];
    let mut read = [0; 1024];
    let engine = AsyncBlockEngine::new(
        Arc::new(Paused {
            disk: RawImageBackend::create_sparse(dir.0.join("parallel"), 1024, 512).unwrap(),
            entered: tx,
            wake: Mutex::new(gate),
        }),
        3,
    )
    .unwrap();
    let write = BlockOp::Write { fua: false };
    let mut other = request(2, write, 512, &mut [&mut second]);
    other.offset = 512;
    for req in [
        request(1, write, 512, &mut [&mut first]),
        other,
        request(3, BlockOp::Flush, 0, &mut []),
        request(4, BlockOp::Read, 1024, &mut [&mut read]),
    ] {
        // SAFETY: distinct buffers remain pinned until drain or engine drop.
        unsafe { engine.submit(req) }.unwrap();
    }
    let next = || rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let mut entered = [next(), next()];
    entered.sort();
    assert_eq!(entered, [0, 512]);
    assert!(rx.try_recv().is_err());
    wake.send(()).unwrap();
    wake.send(()).unwrap();
    assert_eq!(next(), u64::MAX);
    engine.drain().unwrap();
    let mut out = vec![];
    assert_eq!(engine.poll_completions(&mut out), Ok(4));
    assert_eq!(out[2].id, BlockRequestId(3));
    assert_eq!(out[3].id, BlockRequestId(4));
    assert_eq!(read[..512], first);
    assert_eq!(read[512..], second);
}

#[cfg(windows)]
#[test]
fn set_event_failure_preserves_completion_for_retry() {
    use std::os::windows::io::AsRawHandle;
    let dir = TempDir::new();
    let disk = RawImageBackend::create_sparse(dir.0.join("signal-error"), 512, 512).unwrap();
    let engine = AsyncBlockEngine::new(Arc::new(disk), 1).unwrap();
    // A live file handle can be duplicated but SetEvent must reject its object type.
    let file = std::fs::File::create_new(dir.0.join("not-an-event")).unwrap();
    engine
        .set_completion_notifier(Some(NotifierHandle::WindowsEvent(
            file.as_raw_handle() as usize
        )))
        .unwrap();
    drop(file);
    // SAFETY: flush carries no memory segments.
    unsafe { engine.submit(request(88, BlockOp::Flush, 0, &mut [])) }.unwrap();
    assert!(matches!(engine.drain(),Err(VmmError::Storage(e)) if e.contains("SetEvent")));
    let mut out = vec![];
    assert_eq!(engine.poll_completions(&mut out), Ok(1));
    assert_eq!(out[0].status, Ok(0));
    assert_eq!(out[0].id, BlockRequestId(88));
}

#[test]
fn invalid_rw_shapes_do_not_publish_or_touch_disk() {
    let dir = TempDir::new();
    let disk = Arc::new(RawImageBackend::create_sparse(dir.0.join("shapes"), 512, 512).unwrap());
    let mut sector = [5; 512];
    let engine = AsyncBlockEngine::new(disk.clone(), 1).unwrap();
    for req in [
        request(0, BlockOp::Discard, 512, &mut [&mut sector]),
        request(1, BlockOp::Discard, 0, &mut []),
        request(2, BlockOp::Write { fua: true }, 512, &mut []),
        request(
            3,
            BlockOp::Write { fua: false },
            512,
            &mut [&mut sector[..511]],
        ),
    ] {
        // SAFETY: all supplied memory remains pinned until drain.
        assert!(unsafe { engine.submit(req) }.is_err());
    }
    engine.drain().unwrap();
    assert_eq!(engine.poll_completions(&mut vec![]), Ok(0));
    disk.read_at(0, &mut sector).unwrap();
    assert_eq!(sector, [0; 512]);
}

#[test]
fn drop_drains_a_backlog_with_a_final_flush_barrier() {
    let dir = TempDir::new();
    let disk =
        Arc::new(RawImageBackend::create_sparse(dir.0.join("drop-barrier"), 512, 512).unwrap());
    let mut data = [11; 512];
    let engine = AsyncBlockEngine::new(disk.clone(), 4).unwrap();
    let write = request(0, BlockOp::Write { fua: false }, 512, &mut [&mut data]);
    for id in 1..=64 {
        let mut req = write.clone();
        req.id = BlockRequestId(id);
        // SAFETY: workers only read the same pinned buffer through engine destruction.
        unsafe { engine.submit(req) }.unwrap();
    }
    // SAFETY: flush has no guest pointers.
    unsafe { engine.submit(request(65, BlockOp::Flush, 0, &mut [])) }.unwrap();
    drop(engine);
    assert_eq!(Arc::strong_count(&disk), 1);
    let mut output = [0; 512];
    disk.read_at(0, &mut output).unwrap();
    assert_eq!(output, data);
}
