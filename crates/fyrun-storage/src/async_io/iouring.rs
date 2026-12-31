//! Linux x86-64 io_uring ABI. One issuer, no SQPOLL, at most one batch in
//! flight. The kernel cannot consume an SQE before the corresponding enter.
use super::native::{BATCH, Transfer};
use crate::{AsyncIoDriverKind, VmmError, raw::io_error};
use std::{
    fs::File,
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    ptr,
    sync::atomic::{
        AtomicU32,
        Ordering::{Acquire, Release},
    },
};

pub(crate) const KIND: AsyncIoDriverKind = AsyncIoDriverKind::LinuxIoUring;
const SYS_IO_URING_SETUP: i64 = 425;
const SYS_IO_URING_ENTER: i64 = 426;
const IORING_SETUP_SINGLE_ISSUER: u32 = 1 << 12;
const IORING_OP_READ: u8 = 22;
const IORING_OP_WRITE: u8 = 23;
const IORING_OP_FSYNC: u8 = 3;

unsafe extern "C" {
    fn syscall(number: i64, ...) -> i64;
    fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, offset: i64) -> *mut u8;
    fn munmap(addr: *mut u8, len: usize) -> i32;
}

#[repr(C)]
#[derive(Default)]
struct Params {
    sq_entries: u32,
    cq_entries: u32,
    flags: u32,
    options: [u32; 7],
    sq: [u32; 10],
    cq: [u32; 10],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Sqe {
    opcode: u8,
    flags: u8,
    priority: u16,
    fd: i32,
    offset: u64,
    addr: u64,
    len: u32,
    rw_flags: u32,
    token: u64,
    rest: [u64; 3],
}

#[repr(C)]
struct Cqe {
    token: u64,
    result: i32,
    flags: u32,
}

const _: () = {
    assert!(size_of::<Params>() == 120);
    assert!(size_of::<Sqe>() == 64);
    assert!(size_of::<Cqe>() == 16);
};

struct Map {
    base: *mut u8,
    len: usize,
}
impl Map {
    fn new(fd: &OwnedFd, offset: i64, len: usize) -> Result<Self, VmmError> {
        // SAFETY: live ring fd and kernel-provided lengths, shared read/write.
        let base = unsafe { mmap(ptr::null_mut(), len, 3, 1, fd.as_raw_fd(), offset) };
        if base as isize == -1 {
            return Err(io_error(io::Error::last_os_error()));
        }
        Ok(Self { base, len })
    }

    fn counter(&self, off: u32) -> &AtomicU32 {
        // SAFETY: kernel-provided head/tail and mask offsets are aligned u32s in
        // this live mapping. All shared index accesses are atomic.
        unsafe { &*self.base.add(off as usize).cast::<AtomicU32>() }
    }
}
impl Drop for Map {
    fn drop(&mut self) {
        // SAFETY: uniquely owned successful mapping, no remaining users.
        if unsafe { munmap(self.base, self.len) } != 0 {
            eprintln!("fyrun-storage: ring munmap: {}", io::Error::last_os_error());
        }
    }
}

pub(crate) struct Driver {
    sq: Map,
    cq: Map,
    entries: Map,
    ring: OwnedFd,
    file: File,
    p: Params,
    sq_mask: u32,
    cq_mask: u32,
    read_only: bool,
    failed: bool,
}

impl Driver {
    pub fn open(file: File, read_only: bool) -> Result<Option<Self>, VmmError> {
        let mut p = Params {
            flags: IORING_SETUP_SINGLE_ISSUER,
            ..Params::default()
        };
        let ring = loop {
            // SAFETY: writable ABI-sized parameters; no optional pointer fields.
            let fd = unsafe { syscall(SYS_IO_URING_SETUP, BATCH as u32, &mut p as *mut Params) };
            if fd >= 0 {
                // SAFETY: setup returned a fresh fd, closed once by OwnedFd.
                break unsafe { OwnedFd::from_raw_fd(fd as i32) };
            }
            let e = io::Error::last_os_error();
            match e.raw_os_error() {
                Some(1 | 38) => return Ok(None),
                Some(22) if p.flags != 0 => p = Params::default(),
                _ => return Err(io_error(e)),
            }
        };
        if p.sq_entries < BATCH as u32 || p.cq_entries < BATCH as u32 {
            return Err(VmmError::Storage("short io_uring queues".into()));
        }
        let sq = Map::new(&ring, 0, p.sq[6] as usize + p.sq_entries as usize * 4)?;
        let cq = Map::new(
            &ring,
            0x800_0000,
            p.cq[5] as usize + p.cq_entries as usize * 16,
        )?;
        let entries = Map::new(&ring, 0x1000_0000, p.sq_entries as usize * 64)?;
        // The UAPI returns offsets into the mappings, not the masks themselves.
        let sq_mask = sq.counter(p.sq[2]).load(Acquire);
        let cq_mask = cq.counter(p.cq[2]).load(Acquire);
        if sq_mask != p.sq_entries - 1 || cq_mask != p.cq_entries - 1 {
            return Err(VmmError::Storage("invalid io_uring masks".into()));
        }
        let driver = Self {
            sq,
            cq,
            entries,
            ring,
            file,
            p,
            sq_mask,
            cq_mask,
            read_only,
            failed: false,
        };
        match driver.enter(0, 0) {
            Ok(_) => Ok(Some(driver)),
            Err(e) if matches!(e.raw_os_error(), Some(1 | 38)) => Ok(None),
            Err(e) => Err(io_error(e)),
        }
    }

    fn enter(&self, submit: u32, wait: u32) -> io::Result<u32> {
        loop {
            // SAFETY: no sigmask, GETEVENTS for waits only. SQEs and their
            // buffers live until the matching CQ entries are consumed.
            let n = unsafe {
                syscall(
                    SYS_IO_URING_ENTER,
                    self.ring.as_raw_fd(),
                    submit,
                    wait,
                    u32::from(wait != 0),
                    ptr::null::<u8>(),
                    0usize,
                )
            };
            if n >= 0 {
                return Ok(n as u32);
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }

    fn round(&mut self, entries: &[Sqe]) -> Result<[i32; BATCH], VmmError> {
        let mut results = [-5; BATCH];
        if self.failed {
            return Err(VmmError::Storage("io_uring stopped".into()));
        }
        let head = self.sq.counter(self.p.sq[0]).load(Acquire);
        let tail = self.sq.counter(self.p.sq[1]);
        let mut pos = tail.load(Acquire);
        if head != pos {
            return Err(VmmError::Storage("unconsumed SQEs".into()));
        }
        for entry in entries {
            let slot = pos & self.sq_mask;
            // SAFETY: no outstanding SQEs; distinct in-range slots in kernel
            // mappings. Release below publishes both the SQE and its index.
            unsafe {
                self.entries
                    .base
                    .cast::<Sqe>()
                    .add(slot as usize)
                    .write(*entry);
                self.sq
                    .base
                    .add(self.p.sq[6] as usize)
                    .cast::<u32>()
                    .add(slot as usize)
                    .write(slot);
            }
            pos = pos.wrapping_add(1);
        }
        tail.store(pos, Release);
        let mut issued = 0;
        let mut error = None;
        while issued < entries.len() as u32 {
            match self.enter(entries.len() as u32 - issued, 0) {
                Ok(0) => {
                    error = Some(io::Error::other("no submission progress"));
                    break;
                }
                Ok(n) => issued += n,
                Err(e) => {
                    error = Some(e);
                    break;
                }
            }
        }
        let head = self.cq.counter(self.p.cq[0]);
        let tail = self.cq.counter(self.p.cq[1]);
        let mut pos = head.load(Acquire);
        // Even after a partial submission failure, retire every accepted
        // buffer. No SQPOLL means the unused suffix cannot be issued later
        // once this driver is marked failed.
        while issued != 0 {
            let end = tail.load(Acquire);
            if pos == end {
                if let Err(e) = self.enter(0, 1) {
                    error = Some(e);
                    std::thread::yield_now();
                }
                continue;
            }
            let slot = pos & self.cq_mask;
            // SAFETY: acquire observed a published CQE. The sole reader
            // finishes copying it before releasing this slot to the kernel.
            let item = unsafe {
                self.cq
                    .base
                    .add(self.p.cq[5] as usize)
                    .cast::<Cqe>()
                    .add(slot as usize)
                    .read()
            };
            if let Some(result) = results.get_mut(item.token as usize) {
                *result = item.result;
            } else {
                error = Some(io::Error::other("invalid CQE token"));
            }
            pos = pos.wrapping_add(1);
            head.store(pos, Release);
            issued -= 1;
        }
        if let Some(e) = error {
            self.failed = true;
            return Err(io_error(e));
        }
        Ok(results)
    }

    pub fn flush(&mut self) -> Result<(), VmmError> {
        if self.read_only {
            return Ok(());
        }
        let entry = Sqe {
            opcode: IORING_OP_FSYNC,
            fd: self.file.as_raw_fd(),
            ..Sqe::default()
        };
        check(self.round(&[entry])?[0], 0)
    }

    pub fn execute(&mut self, batch: &mut [Transfer]) {
        let mut entries = [Sqe::default(); BATCH];
        let mut vectors = [[0u64; 2]; BATCH];
        for (i, t) in batch.iter_mut().enumerate() {
            let mut entry = Sqe {
                opcode: if t.read() {
                    IORING_OP_READ
                } else {
                    IORING_OP_WRITE
                },
                fd: self.file.as_raw_fd(),
                offset: t.offset(),
                addr: t.buffer() as u64,
                len: t.len() as u32,
                token: i as u64,
                ..Sqe::default()
            };
            if self.p.flags == 0 {
                // Kernels predating SINGLE_ISSUER include 5.1, which has
                // only READV/WRITEV. Keep each iovec stable through reaping.
                vectors[i] = [entry.addr, entry.len as u64];
                entry.opcode = if t.read() { 1 } else { 2 };
                entry.addr = vectors[i].as_ptr() as u64;
                entry.len = 1;
            }
            entries[i] = entry;
        }
        let outcome = self.round(&entries[..batch.len()]);
        for (i, t) in batch.iter_mut().enumerate() {
            t.result = match &outcome {
                Ok(results) => check(results[i], t.len()),
                Err(e) => Err(e.clone()),
            };
        }
    }
}

fn check(result: i32, expected: usize) -> Result<(), VmmError> {
    if result < 0 {
        Err(io_error(io::Error::from_raw_os_error(-result)))
    } else if result as usize != expected {
        Err(VmmError::Storage(format!(
            "short io_uring transfer {result}/{expected}"
        )))
    } else {
        Ok(())
    }
}
