//! Validate host names separately from FUSE framing. Only a leaf may be a
//! symlink, and only lookup/readlink/rename/unlink inspect such a leaf.
use super::{
    FsError::{self, *},
    FsResult,
    local::{LocalDirFsBackend, NODES},
};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

pub(super) fn check_type(is_dir: bool, dir: bool) -> FsResult<()> {
    if is_dir == dir {
        Ok(())
    } else if dir {
        Err(NotDir)
    } else {
        Err(IsDir)
    }
}

pub(super) fn component(n: &str) -> FsResult<()> {
    if n.is_empty() || n == "." || n == ".." || n.contains(['/', '\0']) || n.len() > 255 {
        return Err(Access);
    }
    #[cfg(windows)]
    {
        let upper = n
            .split('.')
            .next()
            .ok_or(Access)?
            .trim_end()
            .to_ascii_uppercase();
        if n.contains(['\\', ':', '*', '?', '"', '<', '>', '|'])
            || n.chars().any(char::is_control)
            || n.ends_with([' ', '.'])
            || matches!(
                upper.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
            )
            || ["COM", "LPT"].iter().any(|p| {
                upper.strip_prefix(p).is_some_and(|s| {
                    matches!(s, "¹" | "²" | "³")
                        || (s.len() == 1 && s.as_bytes()[0].is_ascii_digit())
                })
            })
        {
            return Err(Access);
        }
    }
    Ok(())
}

impl From<io::Error> for FsError {
    fn from(e: io::Error) -> Self {
        use io::ErrorKind as K;
        match e.kind() {
            K::NotFound => NoEntry,
            K::AlreadyExists => Exists,
            K::PermissionDenied => Access,
            K::IsADirectory => IsDir,
            K::NotADirectory => NotDir,
            K::DirectoryNotEmpty => NotEmpty,
            K::InvalidInput | K::InvalidData => Invalid,
            K::StorageFull => NoSpace,
            K::ReadOnlyFilesystem => ReadOnly,
            _ => Io,
        }
    }
}

impl LocalDirFsBackend {
    pub(super) fn validate_target(&self, link: &Path, target: &str) -> FsResult<()> {
        if target.len() > 4096 {
            return Err(NameTooLong);
        }
        let mut path = link.parent().ok_or(Access)?.to_owned();
        for part in target.split('/') {
            component(part)?;
            path.push(part);
            if path == link {
                return Err(Access);
            }
            // A dangling tail is legal. Reject an existing symlink or
            // reparse point at any depth before following the next component.
            match self.checked(&path) {
                Ok(_) | Err(NoEntry) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
    /// Bound the export's live inode and directory entry budgets, including root.
    pub fn with_node_limit(mut self, limit: usize) -> FsResult<Self> {
        if limit > NODES || limit < self.nodes.len().max(self.names.len()) {
            return Err(Invalid);
        }
        self.limit = limit;
        Ok(self)
    }
    pub(super) fn target(&self, path: &Path) -> FsResult<String> {
        let link = fs::read_link(path)?;
        let target = link.to_str().ok_or(Invalid)?;
        #[cfg(windows)]
        let target = target.replace('\\', "/");
        #[cfg(windows)]
        let target = target.as_str();
        self.validate_target(path, target)?;
        Ok(target.to_owned())
    }
    pub(super) fn entry(&self, path: &Path) -> FsResult<PathBuf> {
        if path.symlink_metadata()?.is_symlink() {
            let parent = path.parent().ok_or(Access)?;
            if self.checked(parent)? != parent {
                return Err(Access);
            }
            self.target(path)?;
            Ok(path.to_owned())
        } else {
            self.checked(path)
        }
    }
    pub(super) fn remove_node(&mut self, ino: u64) {
        if let Some(n) = self.nodes.remove(&ino) {
            if n.links > 1 {
                self.names.retain(|_, i| *i != ino);
            } else if let Some(p) = n.path {
                self.names.remove(&p);
            }
        }
    }
    pub(super) fn unlink_name(&mut self, path: &Path) {
        if let Some(ino) = self.names.remove(path)
            && let Some(n) = self.nodes.get_mut(&ino)
        {
            n.links -= 1;
            if n.path.as_deref() == Some(path) {
                n.path = if n.links == 0 {
                    None
                } else {
                    self.names
                        .iter()
                        .find(|(_, id)| **id == ino)
                        .map(|(p, _)| p.clone())
                };
            }
        }
    }
    pub(super) fn rename_names(&mut self, src: &Path, dst: &Path) {
        self.unlink_name(dst);
        let old = std::mem::take(&mut self.names);
        for (path, ino) in old {
            if let Ok(tail) = path.strip_prefix(src) {
                let new = if tail.as_os_str().is_empty() {
                    dst.to_owned()
                } else {
                    dst.join(tail)
                };
                if let Some(n) = self.nodes.get_mut(&ino)
                    && n.path.as_ref() == Some(&path)
                {
                    n.path = Some(new.clone());
                }
                self.names.insert(new, ino);
            } else {
                self.names.insert(path, ino);
            }
        }
    }
    pub(super) fn writable(&self) -> FsResult<()> {
        if self.ro { Err(ReadOnly) } else { Ok(()) }
    }
    pub(super) fn checked(&self, p: &Path) -> FsResult<PathBuf> {
        let metadata = p.symlink_metadata()?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if metadata.file_attributes() & 0x400 != 0 {
                return Err(Access);
            }
        }
        let ty = metadata.file_type();
        if !ty.is_file() && !ty.is_dir() {
            return Err(Access);
        }
        let real = p.canonicalize()?;
        if !real.starts_with(&self.root) {
            return Err(Access);
        }
        Ok(real)
    }
    pub(super) fn path(&self, ino: u64) -> FsResult<PathBuf> {
        let p = self
            .nodes
            .get(&ino)
            .and_then(|n| n.path.as_deref())
            .ok_or(NoEntry)?;
        self.checked(p)
    }
    pub(super) fn child(&self, parent: u64, n: &str) -> FsResult<PathBuf> {
        component(n)?;
        let p = self.path(parent)?;
        check_type(p.metadata()?.is_dir(), true)?;
        let child = p.join(n);
        if child.as_os_str().len() > 4096 {
            return Err(NameTooLong);
        }
        Ok(child)
    }
    pub(super) fn spare(&self) -> FsResult<()> {
        if self.nodes.len().max(self.names.len()) >= self.limit || self.next == u64::MAX {
            return Err(NoMemory);
        }
        Ok(())
    }
}
