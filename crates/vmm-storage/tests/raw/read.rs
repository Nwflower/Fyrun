use std::{
    fs::{self, File},
    io::Write,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    thread,
};
use vmm_contracts::{NotifierHandle, VmmError};
use vmm_storage::{
    AsyncBlockBackend, AsyncReadBlockEngine, BlockBackend, BlockOp, BlockRequest, BlockRequestId,
    BlockSegment, DiskFormat, Qcow2ReadBackend, RawImageBackend,
};

struct Image(PathBuf);

impl Image {
    fn new(data: &[u8]) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.debug/tmp");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!(
            "storage-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = File::create_new(&path).unwrap();
        let image = Self(path);
        file.write_all(data).unwrap();
        image
    }

    fn raw(&self) -> RawImageBackend {
        RawImageBackend::open_read_only(&self.0, 512).unwrap()
    }

    fn qcow(&self) -> Qcow2ReadBackend {
        Qcow2ReadBackend::open_read_only(&self.0).unwrap()
    }

    fn truncate(&self, to: u64) {
        File::options()
            .write(true)
            .open(&self.0)
            .unwrap()
            .set_len(to)
            .unwrap();
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        fs::remove_file(&self.0).unwrap();
    }
}

fn pattern(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i % 251) as u8).collect()
}

fn check_read_only(disk: &dyn BlockBackend) {
    assert!(disk.caps().read_only && disk.caps().supports_flush && !disk.caps().supports_trim);
    let error = Err(VmmError::Storage("read-only backend".into()));
    assert_eq!(disk.write_at(0, &[1; 512]), error);
    assert_eq!(disk.discard(0, 512), error);
    disk.flush().unwrap();
    let mut dst = [0xa5; 512];
    for off in [1, disk.caps().capacity_bytes, u64::MAX - 511] {
        assert!(matches!(
            disk.read_at(off, &mut dst),
            Err(VmmError::Storage(_))
        ));
    }
    assert!(disk.read_at(0, &mut dst[..511]).is_err());
    assert_eq!(dst, [0xa5; 512]);
}

#[test]
fn raw_reads_to_last_sector_and_checks_geometry() {
    let data = pattern(8192);
    let image = Image::new(&data);
    let disk = image.raw();
    assert_eq!(disk.caps().format, DiskFormat::RawSparse);
    check_read_only(&disk);
    let mut dst = vec![0; 7680];
    disk.read_at(512, &mut dst).unwrap();
    assert_eq!(dst, data[512..]);
    let large = RawImageBackend::open_read_only(&image.0, 4096).unwrap();
    assert!(large.read_at(512, &mut dst[..4096]).is_err());
    large.read_at(4096, &mut dst[..4096]).unwrap();
    assert_eq!(dst[..4096], data[4096..]);
    assert!(RawImageBackend::open_read_only(&image.0, 1024).is_err());
    for len in [0, 513] {
        let bad = Image::new(&data[..len]);
        assert!(RawImageBackend::open_read_only(&bad.0, 512).is_err());
    }
}

#[test]
fn raw_short_read_after_truncation_reports_eof() {
    let image = Image::new(&[7; 1024]);
    let disk = image.raw();
    image.truncate(700);
    assert!(matches!(
        disk.read_at(0, &mut [0; 1024]),
        Err(VmmError::Storage(_))
    ));
}

const C: usize = 1024;
const COPIED: u64 = 1 << 63;

fn word(buf: &mut [u8], at: usize, value: u32) {
    buf[at..at + 4].copy_from_slice(&value.to_be_bytes());
}

fn long(buf: &mut [u8], at: usize, value: u64) {
    buf[at..at + 8].copy_from_slice(&value.to_be_bytes());
}

fn qcow3() -> Vec<u8> {
    // Header, L1, L2, data, preallocated zero, refcount table and refcount block.
    let mut b = vec![0; 7 * C];
    word(&mut b, 0, 0x514649fb);
    word(&mut b, 4, 3);
    word(&mut b, 20, 10);
    long(&mut b, 24, (129 * C) as u64);
    word(&mut b, 36, 2);
    long(&mut b, 40, C as u64);
    long(&mut b, 48, (5 * C) as u64);
    word(&mut b, 56, 1);
    word(&mut b, 96, 4);
    word(&mut b, 100, 104);
    long(&mut b, C, COPIED | (2 * C) as u64);
    long(&mut b, 2 * C, COPIED | (3 * C) as u64);
    long(&mut b, 2 * C + 8, COPIED | (4 * C) as u64 | 1);
    b[3 * C..4 * C].copy_from_slice(&pattern(C));
    b[4 * C..5 * C].fill(0xed);
    long(&mut b, 5 * C, (6 * C) as u64);
    for i in 0..7 {
        b[6 * C + 2 * i + 1] = 1;
    }
    b
}

#[test]
fn qcow_reads_partial_data_zero_preallocation_and_holes() {
    let image = Image::new(&qcow3());
    let disk = image.qcow();
    check_read_only(&disk);
    assert_eq!(disk.caps().format, DiskFormat::Qcow2V3);
    let mut dst = vec![0xff; 3 * C - 512];
    disk.read_at(512, &mut dst).unwrap();
    assert_eq!(dst[..512], pattern(C)[512..]);
    assert_eq!(dst[512..], [0; 2 * C]);
    dst.fill(0xff);
    disk.read_at((127 * C) as u64, &mut dst[..2 * C]).unwrap();
    assert_eq!(dst[..2 * C], [0; 2 * C]);
}

#[test]
fn qcow_v2_does_not_parse_v3_fields_or_zero_bit() {
    let mut b = qcow3();
    word(&mut b, 4, 2);
    long(&mut b, 72, 1);
    let image = Image::new(&b);
    let disk = image.qcow();
    let mut dst = [0; C];
    disk.read_at(0, &mut dst).unwrap();
    assert_eq!(dst.as_slice(), pattern(C));
    assert!(disk.read_at(C as u64, &mut dst).is_err());
}

fn reject_header(b: &[u8]) {
    let image = Image::new(b);
    assert!(matches!(
        Qcow2ReadBackend::open_read_only(&image.0),
        Err(VmmError::Storage(_))
    ));
}

#[test]
fn qcow_rejects_invalid_headers_and_unsupported_features() {
    reject_header(&qcow3()[..71]);
    for (at, value) in [
        (0, 0),
        (4, 1),
        (20, 8),
        (20, 22),
        (32, 1),
        (36, 1),
        (100, 103),
    ] {
        let mut b = qcow3();
        word(&mut b, at, value);
        reject_header(&b);
    }
    for (at, value) in [
        (8, 112),
        (24, 0),
        (24, 513),
        (40, 0),
        (40, 512),
        (40, 8192),
        (40, u64::MAX),
        (C, 4097),
        (C, 8192),
        (C, 1024),
    ] {
        let mut b = qcow3();
        long(&mut b, at, value);
        reject_header(&b);
    }
    for flag in [1, 2, 4, 8, 16, 1 << 63] {
        let mut b = qcow3();
        long(&mut b, 72, flag);
        reject_header(&b);
    }
}

#[test]
fn qcow_rejects_compression_reserved_bits_and_bad_data_offsets() {
    for entry in [(1 << 62) | 1, 1 << 61, 2, 512, 1024, 2048, 8192, COPIED] {
        let mut b = qcow3();
        long(&mut b, 2 * C, entry);
        let image = Image::new(&b);
        let mut dst = [9; C];
        assert!(matches!(
            image.qcow().read_at(0, &mut dst),
            Err(VmmError::Storage(_))
        ));
        assert_eq!(dst, [9; C]);
    }
}

fn request(queue_id: u16, id: u64, offset: u64, parts: &mut [&mut [u8]]) -> BlockRequest {
    BlockRequest {
        id: BlockRequestId(id),
        queue_id,
        op: BlockOp::Read,
        offset,
        len: parts.iter().map(|p| p.len() as u64).sum(),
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
fn scatter_across_sector_and_chunk_boundaries() {
    let data = pattern(512 + 65536 + 512);
    let image = Image::new(&data);
    let mut a = [0xff; 19];
    let mut b = vec![0; 65536];
    let mut c = [0xff; 495];
    let engine = AsyncReadBlockEngine::new(Arc::new(image.raw()), 2).unwrap();
    let req = request(7, 35, 512, &mut [&mut a[1..18], &mut b, &mut c]);
    // SAFETY: all three disjoint allocations stay live and untouched until drain.
    unsafe { engine.submit(req) }.unwrap();
    engine.drain().unwrap();
    assert_eq!((a[0], a[18]), (0xff, 0xff));
    assert_eq!(a[1..18], data[512..529]);
    assert_eq!(b, data[529..529 + 65536]);
    assert_eq!(c, data[529 + 65536..]);
    let mut out = vec![];
    assert_eq!(engine.poll_completions(&mut out), Ok(1));
    assert_eq!(out[0].status, Ok(65536 + 512));
    assert_eq!(engine.poll_completions(&mut out), Ok(0));
}

#[test]
fn async_qcow_switches_l2_tables_and_publishes_before_drain() {
    let mut b = qcow3();
    b.resize(9 * C, 0);
    long(&mut b, C + 8, COPIED | (7 * C) as u64);
    long(&mut b, 7 * C, COPIED | (8 * C) as u64);
    b[8 * C..].copy_from_slice(&pattern(C));
    b[6 * C + 15] = 1;
    b[6 * C + 17] = 1;
    let image = Image::new(&b);
    let mut dst = [0xff; 2 * C];
    let engine = AsyncReadBlockEngine::new(Arc::new(image.qcow()), 2).unwrap();
    let req = request(2, 9, (127 * C) as u64, &mut [&mut dst]);
    // SAFETY: the allocation outlives the engine and is read only after completion.
    unsafe { engine.submit(req) }.unwrap();
    let mut out = vec![];
    let start = std::time::Instant::now();
    while engine.poll_completions(&mut out).unwrap() == 0 {
        assert!(start.elapsed().as_secs() < 5);
        thread::yield_now();
    }
    assert_eq!(out[0].status, Ok(2 * C));
    assert_eq!(dst[..C], [0; C]);
    assert_eq!(dst[C..], pattern(C));
}

#[test]
fn concurrent_queues_preserve_ids_and_offsets() {
    let data = pattern(48 * 512);
    let image = Image::new(&data);
    let mut buffers = vec![[0; 512]; 48];
    let engine = AsyncReadBlockEngine::new(Arc::new(image.raw()), 4).unwrap();
    thread::scope(|scope| {
        for (q, group) in buffers.chunks_mut(16).enumerate() {
            let engine = &engine;
            scope.spawn(move || {
                for (i, dst) in group.iter_mut().enumerate() {
                    let req = request(q as u16, i as u64, ((q * 16 + i) * 512) as u64, &mut [dst]);
                    // SAFETY: each request owns a distinct buffer held by the parent until drain.
                    unsafe { engine.submit(req) }.unwrap();
                }
            });
        }
    });
    engine.drain().unwrap();
    let mut out = vec![];
    assert_eq!(engine.poll_completions(&mut out), Ok(48));
    out.sort_by_key(|c| (c.queue_id, c.id.0));
    for (i, c) in out.iter().enumerate() {
        assert_eq!((c.queue_id, c.id.0), ((i / 16) as u16, (i % 16) as u64));
        assert_eq!(c.status, Ok(512));
        assert_eq!(buffers[i], data[i * 512..(i + 1) * 512]);
    }
}

#[test]
fn invalid_submissions_do_not_touch_memory_or_publish_completions() {
    let image = Image::new(&[1; 1024]);
    let mut dst = [0xdd; 512];
    let engine = AsyncReadBlockEngine::new(Arc::new(image.raw()), 1).unwrap();
    let read = request(0, 4, 0, &mut [&mut dst]);
    for (op, offset, len) in [
        (BlockOp::Write { fua: true }, 0, 512),
        (BlockOp::Discard, 0, 512),
        (BlockOp::Flush, 0, 0),
        (BlockOp::Read, 0, 1024),
        (BlockOp::Read, 1, 512),
        (BlockOp::Read, 0, 511),
        (BlockOp::Read, 1024, 512),
        (BlockOp::Read, u64::MAX - 511, 512),
    ] {
        let req = BlockRequest {
            op,
            offset,
            len,
            ..read.clone()
        };
        // SAFETY: dst remains valid and untouched until drain, even on unexpected success.
        assert!(unsafe { engine.submit(req) }.is_err());
    }
    engine.drain().unwrap();
    assert_eq!(dst, [0xdd; 512]);
    assert_eq!(engine.poll_completions(&mut vec![]), Ok(0));
}

#[test]
fn flush_backpressure_notifiers_and_reuse_after_drain() {
    let image = Image::new(&[0; 512]);
    assert!(AsyncReadBlockEngine::new(Arc::new(image.raw()), 0).is_err());
    let engine = AsyncReadBlockEngine::new(Arc::new(image.raw()), 2).unwrap();
    engine
        .set_completion_notifier(Some(NotifierHandle::Mock(1)))
        .unwrap();
    engine.set_completion_notifier(None).unwrap();
    for handle in [
        NotifierHandle::WindowsEvent(1),
        NotifierHandle::LinuxEventFd(2),
    ] {
        assert!(matches!(
            engine.set_completion_notifier(Some(handle)),
            Err(VmmError::Unsupported(_))
        ));
    }
    let flush = |id| {
        let req = BlockRequest {
            op: BlockOp::Flush,
            ..request(3, id, 0, &mut [])
        };
        // SAFETY: Flush carries no guest pointers.
        unsafe { engine.submit(req) }
    };
    for id in 0..1024 {
        flush(id).unwrap();
    }
    assert!(flush(1024).is_err());
    engine.drain().unwrap();
    let mut out = vec![];
    assert_eq!(engine.poll_completions(&mut out), Ok(1024));
    assert!(out.iter().all(|c| c.queue_id == 3 && c.status == Ok(0)));
    flush(1024).unwrap();
    engine.drain().unwrap();
    assert_eq!(engine.poll_completions(&mut out), Ok(1));
    assert_eq!(out[1024].id, BlockRequestId(1024));
}

#[test]
fn io_error_completes_and_drop_joins_without_explicit_drain() {
    let image = Image::new(&[7; 1024]);
    let backend = Arc::new(image.raw());
    image.truncate(512);
    let mut dst = [0; 512];
    let engine = AsyncReadBlockEngine::new(backend.clone(), 2).unwrap();
    let bad = request(2, 1, 512, &mut [&mut dst]);
    // SAFETY: dst remains writable until drain.
    unsafe { engine.submit(bad) }.unwrap();
    engine.drain().unwrap();
    let mut out = vec![];
    assert_eq!(engine.poll_completions(&mut out), Ok(1));
    assert!(matches!(out[0].status, Err(VmmError::Storage(_))));
    let good = request(2, 2, 0, &mut [&mut dst]);
    // SAFETY: dst outlives the engine and is only inspected after all workers join.
    unsafe { engine.submit(good) }.unwrap();
    drop(engine);
    assert_eq!(dst, [7; 512]);
    assert_eq!(Arc::strong_count(&backend), 1);
}
