//! Shared FUSE session and host-facing operations. No raw guest addresses
//! or host paths cross the backend boundary.
mod attr;
mod local;
mod local_namespace;
mod proto;
mod state;

pub use local::LocalDirFsBackend;
pub(super) use proto::flags;
pub(super) use state::LIMIT as STATE_LIMIT;

use super::*;
use std::time::SystemTime;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum FsError {
    NoEntry = 2,
    Io = 5,
    NoAddress = 6,
    BadHandle = 9,
    Again = 11,
    NoMemory = 12,
    Access = 13,
    Exists = 17,
    NotDir = 20,
    IsDir = 21,
    Invalid = 22,
    TooMany = 24,
    NoSpace = 28,
    ReadOnly = 30,
    NameTooLong = 36,
    Unsupported = 38,
    NotEmpty = 39,
    NoData = 61,
    Protocol = 71,
    Overflow = 75,
    NotSupported = 95,
}
pub type FsResult<T> = std::result::Result<T, FsError>;

pub struct FsAttr {
    pub ino: u64,
    pub size: u64,
    pub mode: u32,
    pub atime: SystemTime,
    pub mtime: SystemTime,
    pub ctime: SystemTime,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
}
#[derive(Default)]
pub struct FsChanges {
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub ctime: Option<SystemTime>,
    pub kill_suidgid: bool,
    pub size: Option<u64>,
    pub mode: Option<u32>,
    pub atime: Option<SystemTime>,
    pub mtime: Option<SystemTime>,
    pub handle: Option<u64>,
}

/// Lookup, mkdir, create, symlink, link and each PLUS entry acquire one reference.
/// Snapshot data is private to the export. Restore must replace tables atomically
/// and must never truncate or create host files.
pub trait FsBackend: Send {
    fn lookup(&mut self, parent: u64, name: &str) -> FsResult<FsAttr>;
    fn readlink(&self, _ino: u64) -> FsResult<String> {
        Err(FsError::Unsupported)
    }
    fn symlink(&mut self, _parent: u64, _name: &str, _target: &str) -> FsResult<FsAttr> {
        Err(FsError::Unsupported)
    }
    fn link(&mut self, _parent: u64, _name: &str, _old: u64) -> FsResult<FsAttr> {
        Err(FsError::Unsupported)
    }
    fn access(&self, _ino: u64, _mask: u32, _uid: u32, _gid: u32) -> FsResult<()> {
        Err(FsError::Unsupported)
    }
    fn lseek(&mut self, _ino: u64, _fh: u64, _offset: u64, _whence: u32) -> FsResult<u64> {
        Err(FsError::Unsupported)
    }
    fn fallocate(
        &mut self,
        _ino: u64,
        _fh: u64,
        _offset: u64,
        _len: u64,
        _mode: u32,
    ) -> FsResult<()> {
        Err(FsError::Unsupported)
    }
    fn forget(&mut self, ino: u64, count: u64);
    fn getattr(&self, ino: u64) -> FsResult<FsAttr>;
    fn setattr(&mut self, ino: u64, changes: FsChanges) -> FsResult<FsAttr>;
    fn open(&mut self, ino: u64, flags: u32, dir: bool) -> FsResult<u64>;
    fn read(&mut self, ino: u64, fh: u64, offset: u64, size: usize) -> FsResult<Vec<u8>>;
    fn write(&mut self, ino: u64, fh: u64, offset: u64, data: &[u8]) -> FsResult<u32>;
    fn sync(&mut self, ino: u64, fh: u64, data_only: bool) -> FsResult<()>;
    fn release(&mut self, ino: u64, fh: u64, dir: bool) -> FsResult<()>;
    /// Return at most the entries fitting the FUSE byte budget, in cookie order.
    fn readdir(
        &mut self,
        ino: u64,
        fh: u64,
        offset: u64,
        size: usize,
        plus: bool,
    ) -> FsResult<Vec<(String, FsAttr)>>;
    fn mkdir(&mut self, parent: u64, name: &str, mode: u32) -> FsResult<FsAttr>;
    fn unlink(&mut self, parent: u64, name: &str, dir: bool) -> FsResult<()>;
    fn rename(
        &mut self,
        parent: u64,
        name: &str,
        target: u64,
        new: &str,
        flags: u32,
    ) -> FsResult<()>;
    fn create(&mut self, parent: u64, name: &str, mode: u32, flags: u32)
    -> FsResult<(FsAttr, u64)>;
    /// Blocks, free blocks, available blocks (4096 bytes), inodes and free inodes.
    fn statfs(&self) -> FsResult<[u64; 5]>;
    fn reset(&mut self);
    fn save(&self) -> Result<Vec<u8>>;
    fn restore(&mut self, snapshot: &[u8]) -> Result<()>;
}

pub(super) struct Info {
    pub config: [u8; 40],
    pub dax: Option<u64>,
    backend: Mutex<Box<dyn FsBackend>>,
}
impl Info {
    pub fn backend(&self) -> Result<MutexGuard<'_, Box<dyn FsBackend>>> {
        self.backend
            .lock()
            .map_err(|_| fault("filesystem poisoned"))
    }
    pub fn reset(&self) -> Result<()> {
        self.backend()?.reset();
        Ok(())
    }
}
#[derive(Default, Clone, Copy)]
pub(super) struct Session {
    pub minor: u32,
    pub flags: u32,
}

impl VirtioPci {
    pub fn fs(
        mem: Arc<dyn GuestMemory>,
        sink: Arc<dyn IrqSink>,
        gsi: u32,
        backend: impl FsBackend + 'static,
        tag: &str,
        requests: u32,
        dax: Option<u64>,
    ) -> Result<Self> {
        if tag.is_empty()
            || tag.len() > 36
            || tag.contains('\0')
            || !(1..=31).contains(&requests)
            || dax.is_some_and(|n| n < 4096 || !n.is_power_of_two())
        {
            return Err(fault("invalid filesystem tag, queue count or DAX size"));
        }
        let mut config = [0; 40];
        config[..tag.len()].copy_from_slice(tag.as_bytes());
        config[36..].copy_from_slice(&requests.to_le_bytes());
        Ok(Self::new(
            mem,
            sink,
            gsi,
            Backend::Fs(Info {
                config,
                dax,
                backend: Mutex::new(Box::new(backend)),
            }),
            Media::default(),
            requests as usize + 1,
        ))
    }
    pub fn dax_size(&self) -> Option<u64> {
        if let Backend::Fs(f) = &self.backend {
            f.dax
        } else {
            None
        }
    }
    pub fn bar4_gpa(&self) -> Result<Option<u64>> {
        let s = self.lock()?;
        Ok(self.dax_size().map(|_| s.regs.bar4))
    }
    pub(super) fn fs_request(&self, info: &Info, i: usize, chain: Chain) -> Result<Batch> {
        if i == 0 {
            let mut s = self.lock()?;
            let active = s.media.fs.minor != 0;
            let out = proto::hiprio(&chain.input, chain.capacity, active, &mut s.forgets);
            return Ok(vec![(chain, out)]);
        }
        let mut session = self.lock()?.media.fs;
        let mut backend = info.backend()?;
        let out = proto::dispatch(&mut **backend, &mut session, &chain.input, chain.capacity);
        drop(backend);
        self.lock()?.media.fs = session;
        Ok(vec![(chain, out)])
    }
}

// One owner for queue zero, another for all normal queues sharing the
// backend. A notification may reenter while normal host I/O is blocked.
// The last owner performs reset and releases the quiesce interlock.
impl VirtioPci {
    pub(super) fn service_fs<'a>(
        &'a self,
        info: &Info,
        mut s: MutexGuard<'a, State>,
    ) -> Result<()> {
        let dma = Dma {
            dev: self,
            epoch: s.epoch,
            features: s.regs.features,
        };
        let mut budget = usize::from(MAX_QUEUE) * s.regs.queues.len();
        let mut media = Media::default();
        loop {
            let runnable = s.pending & !s.fs_active;
            let drain = s.fs_active & !1 == 0 && !s.forgets.is_empty();
            if s.resetting {
                if s.fs_active != 0 {
                    return Ok(());
                }
                s.busy = true;
                s.forgets.clear();
                drop(s);
                return self.finish_reset(media);
            }
            if !drain && (runnable == 0 || budget == 0 || !s.regs.running()) {
                s.busy = s.fs_active != 0;
                drop(s);
                return self.deliver();
            }
            s.busy = true;
            let lane = if drain || runnable & 1 == 0 { !1 } else { 1 };
            s.fs_active |= lane;
            let result = if drain {
                let counts = std::mem::take(&mut s.forgets);
                drop(s);
                info.backend().map(|mut b| {
                    for (ino, n) in counts {
                        b.forget(ino, n);
                    }
                })
            } else {
                let i = runnable.trailing_zeros() as usize;
                s.pending &= !(1 << i);
                let mut q = s.regs.queues[i];
                drop(s);
                budget -= 1;
                self.step(&dma, &mut media, i, &mut q)
            };
            s = self.lock()?;
            s.fs_active &= !lane;
            if !s.resetting
                && let Err(error) = result
            {
                s.busy = s.fs_active != 0;
                s.pending = 0;
                s.regs.status |= NEEDS_RESET;
                s.regs.changed();
                drop(s);
                self.deliver()?;
                return Err(error);
            }
        }
    }
}
