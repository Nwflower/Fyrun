//! Single-owner local export. The host must exclude concurrent namespace
//! replacement by untrusted processes (std has no portable openat2 equivalent).
use super::local_namespace::check_type;
pub(super) use super::local_namespace::component;
use super::{FsAttr, FsBackend, FsChanges, FsError::*, FsResult, Result, proto};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub(super) const NODES: usize = 65536;
pub(super) const HANDLES: usize = 1024;
#[derive(Default)]
pub(super) struct Node {
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub ctime: Option<std::time::SystemTime>,
    pub links: u32,
    pub path: Option<PathBuf>,
    pub refs: u64,
    pub mode: Option<u32>,
}
pub(super) struct Handle {
    pub ino: u64,
    pub access: u32,
    pub file: Option<File>,
}
type Capacity = fn(&Path) -> io::Result<[u64; 3]>;
pub struct LocalDirFsBackend {
    pub(super) names: BTreeMap<PathBuf, u64>,
    pub(super) limit: usize,
    pub(super) root: PathBuf,
    pub(super) ro: bool,
    pub(super) nodes: BTreeMap<u64, Node>,
    pub(super) handles: BTreeMap<u64, Handle>,
    pub(super) next: u64,
    pub(super) next_fh: u64,
    pub(super) capacity: Option<Capacity>,
}

impl LocalDirFsBackend {
    pub fn new(path: impl AsRef<Path>, read_only: bool) -> io::Result<Self> {
        let root = path.as_ref().canonicalize()?;
        if !root.metadata()?.is_dir() {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        let mut fs = Self {
            names: BTreeMap::new(),
            limit: NODES,
            root,
            ro: read_only,
            nodes: BTreeMap::new(),
            handles: BTreeMap::new(),
            next: 2,
            next_fh: 1,
            capacity: None,
        };
        fs.reset();
        Ok(fs)
    }
    /// Provide total, free and available 4 KiB blocks from the machine layer.
    pub fn with_capacity(mut self, provider: fn(&Path) -> io::Result<[u64; 3]>) -> Self {
        self.capacity = Some(provider);
        self
    }
    fn spare_handle(&self) -> FsResult<()> {
        if self.handles.len() >= HANDLES || self.next_fh == u64::MAX {
            return Err(TooMany);
        }
        Ok(())
    }
    fn record(&mut self, path: PathBuf, mode: Option<u32>) -> FsResult<FsAttr> {
        if let Some(&ino) = self.names.get(&path) {
            let node = self.nodes.get_mut(&ino).ok_or(NoEntry)?;
            node.refs = node.refs.checked_add(1).ok_or(Overflow)?;
            let result = self.getattr(ino);
            if result.is_err() {
                self.forget(ino, 1);
            }
            return result;
        }
        self.spare()?;
        let ino = self.next;
        self.next += 1;
        self.names.insert(path.clone(), ino);
        self.nodes.insert(
            ino,
            Node {
                path: Some(path),
                refs: 1,
                mode,
                links: 1,
                ..Node::default()
            },
        );
        let result = self.getattr(ino);
        if result.is_err() {
            self.remove_node(ino);
        }
        result
    }
    pub(super) fn handle(&mut self, ino: u64, fh: u64) -> FsResult<&mut Handle> {
        self.handles
            .get_mut(&fh)
            .filter(|h| h.ino == ino)
            .ok_or(BadHandle)
    }
    fn add_handle(&mut self, ino: u64, access: u32, file: Option<File>) -> u64 {
        let fh = self.next_fh;
        self.next_fh += 1;
        self.handles.insert(fh, Handle { ino, access, file });
        fh
    }
}

impl FsBackend for LocalDirFsBackend {
    fn reset(&mut self) {
        self.handles.clear();
        self.nodes.clear();
        self.names.clear();
        self.names.insert(self.root.clone(), 1);
        self.nodes.insert(
            1,
            Node {
                path: Some(self.root.clone()),
                refs: 1,
                mode: None,
                links: 1,
                ..Node::default()
            },
        );
        self.next = 2;
        self.next_fh = 1;
    }
    fn lookup(&mut self, parent: u64, n: &str) -> FsResult<FsAttr> {
        self.record(self.entry(&self.child(parent, n)?)?, None)
    }
    fn forget(&mut self, ino: u64, count: u64) {
        if ino != 1
            && let Some(n) = self.nodes.get_mut(&ino)
        {
            n.refs = n.refs.saturating_sub(count);
            if n.refs == 0 && !self.handles.values().any(|h| h.ino == ino) {
                self.remove_node(ino);
            }
        }
    }
    fn getattr(&self, ino: u64) -> FsResult<FsAttr> {
        let node = self.nodes.get(&ino).ok_or(NoEntry)?;
        let meta = if let Some(p) = &node.path {
            self.entry(p)?.symlink_metadata()?
        } else {
            self.handles
                .values()
                .find(|h| h.ino == ino)
                .and_then(|h| h.file.as_ref())
                .ok_or(NoEntry)?
                .metadata()?
        };
        let mut attr = Self::metadata(ino, meta, node.mode)?;
        attr.uid = node.uid.unwrap_or(attr.uid);
        attr.gid = node.gid.unwrap_or(attr.gid);
        attr.ctime = node.ctime.unwrap_or(attr.ctime);
        attr.nlink = attr.nlink.max(node.links);
        if attr.mode >> 12 == 10 {
            attr.size = self.readlink(ino)?.len() as u64;
        }
        Ok(attr)
    }
    fn setattr(&mut self, ino: u64, c: FsChanges) -> FsResult<FsAttr> {
        self.change(ino, c)
    }
    fn access(&self, ino: u64, mask: u32, uid: u32, gid: u32) -> FsResult<()> {
        let a = self.getattr(ino)?;
        if mask & !7 != 0 {
            return Err(Invalid);
        }
        if mask & 2 != 0 {
            self.writable()?;
        }
        let bits = if uid == 0 {
            if a.mode & 0o111 != 0 || a.mode & 0o170000 == 0o040000 {
                7
            } else {
                6
            }
        } else if uid == a.uid {
            a.mode >> 6
        } else if gid == a.gid {
            a.mode >> 3
        } else {
            a.mode
        };
        if mask & !bits != 0 {
            return Err(Access);
        }
        Ok(())
    }
    fn lseek(&mut self, ino: u64, fh: u64, offset: u64, whence: u32) -> FsResult<u64> {
        let f = self.handle(ino, fh)?.file.as_mut().ok_or(IsDir)?;
        let len = f.metadata()?.len();
        match whence {
            0 if offset <= i64::MAX as u64 => f.seek(SeekFrom::Start(offset)).map_err(Into::into),
            1 => f.seek(SeekFrom::Current(offset as i64)).map_err(Into::into),
            2 => f.seek(SeekFrom::End(offset as i64)).map_err(Into::into),
            3 | 4 if offset >= len => Err(NoAddress),
            3 => Ok(offset),
            4 => Ok(len),
            _ => Err(Invalid),
        }
    }
    fn fallocate(&mut self, ino: u64, fh: u64, offset: u64, len: u64, mode: u32) -> FsResult<()> {
        self.writable()?;
        let h = self.handle(ino, fh)?;
        if h.access == 0 {
            return Err(BadHandle);
        }
        let f = h.file.as_mut().ok_or(IsDir)?;
        let end = offset
            .checked_add(len)
            .filter(|v| *v <= i64::MAX as u64)
            .ok_or(Overflow)?;
        if len == 0 {
            return Err(Invalid);
        }
        if mode != 0 {
            return Err(NotSupported);
        }
        let file_len = f.metadata()?.len();
        if end > file_len {
            if end - file_len > super::queue::MAX_BYTES as u64 {
                return Err(NotSupported);
            }
            f.seek(SeekFrom::Start(file_len))?;
            io::copy(&mut io::repeat(0).take(end - file_len), f)?;
        }
        Ok(())
    }
    fn readlink(&self, ino: u64) -> FsResult<String> {
        self.target(
            self.nodes
                .get(&ino)
                .and_then(|n| n.path.as_deref())
                .ok_or(NoEntry)?,
        )
    }
    fn symlink(&mut self, parent: u64, name: &str, target: &str) -> FsResult<FsAttr> {
        self.writable()?;
        self.spare()?;
        let dest = self.child(parent, name)?;
        self.validate_target(&dest, target)?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, &dest)?;
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(target, &dest)?;
        self.record(dest, None)
    }
    fn link(&mut self, parent: u64, name: &str, old: u64) -> FsResult<FsAttr> {
        self.writable()?;
        self.spare()?;
        let path = self.path(old)?;
        check_type(path.metadata()?.is_dir(), false)?;
        let dest = self.child(parent, name)?;
        let node = self.nodes.get_mut(&old).ok_or(NoEntry)?;
        let refs = node.refs.checked_add(1).ok_or(Overflow)?;
        fs::hard_link(path, &dest)?;
        node.refs = refs;
        node.links += 1;
        self.names.insert(dest, old);
        self.getattr(old)
    }
    fn open(&mut self, ino: u64, flags: u32, dir: bool) -> FsResult<u64> {
        self.spare_handle()?;
        let access = flags & 3;
        if access == 3 {
            return Err(Invalid);
        }
        if access != 0 || flags & 512 != 0 {
            self.writable()?;
        }
        let p = self.path(ino)?;
        check_type(p.metadata()?.is_dir(), dir)?;
        let file = if dir {
            None
        } else {
            Some(
                OpenOptions::new()
                    .read(access != 1)
                    .write(access != 0)
                    .truncate(flags & 512 != 0)
                    .open(p)?,
            )
        };
        Ok(self.add_handle(ino, access, file))
    }
    fn read(&mut self, ino: u64, fh: u64, offset: u64, size: usize) -> FsResult<Vec<u8>> {
        let h = self.handle(ino, fh)?;
        if h.access == 1 {
            return Err(Access);
        }
        let f = h.file.as_mut().ok_or(IsDir)?;
        f.seek(SeekFrom::Start(offset))?;
        let mut data = Vec::new();
        f.take(size as u64).read_to_end(&mut data)?;
        Ok(data)
    }
    fn write(&mut self, ino: u64, fh: u64, offset: u64, data: &[u8]) -> FsResult<u32> {
        self.writable()?;
        let h = self.handle(ino, fh)?;
        if h.access == 0 {
            return Err(Access);
        }
        let f = h.file.as_mut().ok_or(IsDir)?;
        f.seek(SeekFrom::Start(offset))?;
        Ok(f.write(data)? as u32)
    }
    fn sync(&mut self, ino: u64, fh: u64, data_only: bool) -> FsResult<()> {
        let h = self.handle(ino, fh)?;
        let f = h.file.as_mut().ok_or(IsDir)?;
        if h.access != 0 {
            if data_only {
                f.sync_data()?;
            } else {
                f.sync_all()?;
            }
        }
        Ok(())
    }
    fn release(&mut self, ino: u64, fh: u64, dir: bool) -> FsResult<()> {
        check_type(self.handle(ino, fh)?.file.is_none(), dir)?;
        self.handles.remove(&fh);
        self.forget(ino, 0);
        Ok(())
    }
    fn mkdir(&mut self, parent: u64, n: &str, mode: u32) -> FsResult<FsAttr> {
        self.writable()?;
        self.spare()?;
        let p = self.child(parent, n)?;
        fs::create_dir(&p)?;
        Self::set_mode(&p, mode)?;
        self.record(self.checked(&p)?, Some(mode & 0o7777))
    }
    fn create(&mut self, parent: u64, n: &str, mode: u32, flags: u32) -> FsResult<(FsAttr, u64)> {
        self.writable()?;
        self.spare()?;
        self.spare_handle()?;
        let p = self.child(parent, n)?;
        let access = flags & 3;
        if access == 3 {
            return Err(Invalid);
        }
        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .read(access != 1)
            .open(&p)?;
        Self::set_mode(&p, mode)?;
        let a = self.record(self.checked(&p)?, Some(mode & 0o7777))?;
        let fh = self.add_handle(a.ino, access, Some(file));
        Ok((a, fh))
    }
    fn unlink(&mut self, parent: u64, n: &str, dir: bool) -> FsResult<()> {
        self.writable()?;
        let p = self.entry(&self.child(parent, n)?)?;
        check_type(p.symlink_metadata()?.is_dir(), dir)?;
        if dir {
            fs::remove_dir(&p)?;
        } else {
            fs::remove_file(&p)?;
        }
        self.unlink_name(&p);
        Ok(())
    }
    fn rename(&mut self, parent: u64, n: &str, target: u64, new: &str, flags: u32) -> FsResult<()> {
        self.writable()?;
        if flags > 1 {
            return Err(Invalid);
        }
        let src = self.entry(&self.child(parent, n)?)?;
        let mut dst = self.child(target, new)?;
        match self.entry(&dst) {
            Ok(_) if flags == 1 => return Err(Exists),
            Ok(p) => {
                if src == p {
                    return Ok(());
                }
                check_type(
                    p.symlink_metadata()?.is_dir(),
                    src.symlink_metadata()?.is_dir(),
                )?;
                dst = p;
            }
            Err(NoEntry) => {}
            Err(e) => return Err(e),
        }
        if self
            .names
            .get(&src)
            .is_some_and(|id| Some(id) == self.names.get(&dst))
        {
            return Ok(());
        }
        fs::rename(&src, &dst)?;
        self.rename_names(&src, &dst);
        Ok(())
    }
    fn statfs(&self) -> FsResult<[u64; 5]> {
        let [blocks, free, avail] = match self.capacity {
            Some(f) => f(&self.root)?,
            None => [0; 3],
        };
        Ok([
            blocks,
            free,
            if self.ro { 0 } else { avail },
            self.limit as u64,
            (self.limit - self.nodes.len().max(self.names.len())) as u64,
        ])
    }
    fn readdir(
        &mut self,
        ino: u64,
        fh: u64,
        offset: u64,
        mut size: usize,
        plus: bool,
    ) -> FsResult<Vec<(String, FsAttr)>> {
        if self.handle(ino, fh)?.file.is_some() {
            return Err(NotDir);
        }
        // Resolve the page before PLUS acquires references. If any subsequent
        // lookup fails, release all references for the undelivered response.
        let mut names = Vec::new();
        for (index, item) in self.path(ino)?.read_dir()?.enumerate() {
            let item = item?;
            if (index as u64) < offset {
                continue;
            }
            let name = item.file_name().into_string().map_err(|_| Invalid)?;
            let len = proto::dir_size(name.len(), plus);
            if len > size {
                break;
            }
            names.push(name);
            size -= len;
        }
        let mut entries: Vec<(String, FsAttr)> = Vec::new();
        for name in names {
            let result = if plus {
                self.lookup(ino, &name)
            } else {
                self.child(ino, &name)
                    .and_then(|p| self.entry(&p))
                    .and_then(|p| Self::metadata(u64::MAX, p.symlink_metadata()?, None))
            };
            match result {
                Ok(a) => entries.push((name, a)),
                Err(e) => {
                    if plus {
                        for (_, a) in entries {
                            self.forget(a.ino, 1);
                        }
                    }
                    return Err(e);
                }
            }
        }
        Ok(entries)
    }
    fn save(&self) -> Result<Vec<u8>> {
        self.snapshot()
    }
    fn restore(&mut self, bytes: &[u8]) -> Result<()> {
        self.reopen(bytes)
    }
}
