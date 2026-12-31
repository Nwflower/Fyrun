//! Host metadata conversion and permission policy.
use super::{FsAttr, FsBackend, FsChanges, FsError::*, FsResult, LocalDirFsBackend};
use std::fs::{FileTimes, OpenOptions};
use std::{fs, io, path::Path};
impl LocalDirFsBackend {
    pub(super) fn change(&mut self, ino: u64, c: FsChanges) -> FsResult<FsAttr> {
        self.writable()?;
        let path = self.path(ino)?;
        if let Some(fh) = c.handle {
            let h = self.handle(ino, fh)?;
            if h.access == 0 && c.size.is_some() {
                return Err(Access);
            }
        }
        if c.size.is_some() || c.atime.is_some() || c.mtime.is_some() {
            let dir = path.metadata()?.is_dir();
            if dir && c.size.is_some() {
                return Err(IsDir);
            }
            let mut opts = OpenOptions::new();
            opts.read(dir).write(!dir);
            #[cfg(windows)]
            if dir {
                use std::os::windows::fs::OpenOptionsExt;
                opts.access_mode(0x100).custom_flags(0x02000000);
            }
            let f = opts.open(&path)?;
            if let Some(n) = c.size {
                f.set_len(n)?;
            }
            if c.atime.is_some() || c.mtime.is_some() {
                let mut times = FileTimes::new();
                if let Some(t) = c.atime {
                    times = times.set_accessed(t);
                }
                if let Some(t) = c.mtime {
                    times = times.set_modified(t);
                }
                f.set_times(times)?;
            }
        }
        let mut mode = c.mode;
        if c.kill_suidgid {
            mode = Some(mode.unwrap_or(self.getattr(ino)?.mode) & !0o6000);
        }
        let node = self.nodes.get_mut(&ino).ok_or(NoEntry)?;
        if let Some(mode) = mode {
            Self::set_mode(&path, mode)?;
            node.mode = Some(mode & 0o7777);
        }
        node.uid = c.uid.or(node.uid);
        node.gid = c.gid.or(node.gid);
        node.ctime = c.ctime.or(node.ctime);
        self.getattr(ino)
    }

    pub(super) fn metadata(ino: u64, m: fs::Metadata, mode: Option<u32>) -> FsResult<FsAttr> {
        let dir = m.is_dir();
        #[cfg(unix)]
        let (perm, uid, gid, nlink) = {
            use std::os::unix::fs::MetadataExt;
            (m.mode() & 0o7777, m.uid(), m.gid(), m.nlink() as u32)
        };
        #[cfg(not(unix))]
        let (perm, uid, gid, nlink) = (
            if dir {
                0o755
            } else if m.permissions().readonly() {
                0o444
            } else {
                0o644
            },
            0,
            0,
            if dir { 2 } else { 1 },
        );
        let mtime = m.modified()?;
        Ok(FsAttr {
            ino,
            size: m.len(),
            mode: (if m.is_symlink() {
                0o120000
            } else if dir {
                0o040000
            } else {
                0o100000
            }) | mode.unwrap_or(perm),
            atime: m.accessed()?,
            mtime,
            ctime: match m.created() {
                Ok(t) => t,
                Err(e) if e.kind() == io::ErrorKind::Unsupported => mtime,
                Err(e) => return Err(e.into()),
            },
            uid,
            gid,
            nlink,
        })
    }
    pub(super) fn set_mode(p: &Path, mode: u32) -> FsResult<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(p, fs::Permissions::from_mode(mode & 0o1777))?;
        }
        #[cfg(not(unix))]
        {
            let mut permissions = p.metadata()?.permissions();
            permissions.set_readonly(mode & 0o222 == 0);
            fs::set_permissions(p, permissions)?;
        }
        Ok(())
    }
}
