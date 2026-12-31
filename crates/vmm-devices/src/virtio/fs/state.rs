//! Reopen relative names in a replacement table. Host file contents belong
//! to the export and are outside the device checkpoint.
use super::*;
use local::{HANDLES, NODES, Node, component};
use std::path::PathBuf;
use vmstate::{Decoder, invalid, io};

pub(in crate::virtio) const LIMIT: usize = (NODES * (4096 + 96)) + (1 << 16);
impl LocalDirFsBackend {
    fn save_name(&self, out: &mut Vec<u8>, p: &std::path::Path) -> Result<()> {
        let rel = p.strip_prefix(&self.root).map_err(|_| invalid())?;
        let path = rel.to_str().ok_or_else(invalid)?;
        #[cfg(windows)]
        let path = path.replace('\\', "/");
        if path.len() > 4096 {
            return Err(invalid());
        }
        out.extend((path.len() as u32).to_le_bytes());
        out.extend(path.as_bytes());
        Ok(())
    }
    pub(super) fn snapshot(&self) -> Result<Vec<u8>> {
        let mut out = vec![self.ro as u8];
        out.extend(self.next.to_le_bytes());
        out.extend(self.next_fh.to_le_bytes());
        let extended = self
            .nodes
            .values()
            .any(|n| n.uid.is_some() || n.gid.is_some() || n.ctime.is_some() || n.links > 1);
        out.extend((self.nodes.len() as u32 | ((extended as u32) << 31)).to_le_bytes());
        for (&ino, n) in &self.nodes {
            out.extend(ino.to_le_bytes());
            out.extend(n.refs.to_le_bytes());
            out.extend(n.mode.unwrap_or(u32::MAX).to_le_bytes());
            if extended {
                for id in [n.uid, n.gid] {
                    out.push(id.is_some().into());
                    if let Some(id) = id {
                        out.extend(id.to_le_bytes());
                    }
                }
                out.push(n.ctime.is_some().into());
                if let Some(t) = n.ctime {
                    let delta = t.duration_since(std::time::UNIX_EPOCH);
                    out.push(delta.is_err().into());
                    let span = delta.unwrap_or_else(|e| e.duration());
                    out.extend(span.as_secs().to_le_bytes());
                    out.extend(span.subsec_nanos().to_le_bytes());
                }
            }
            let Some(p) = &n.path else {
                if self.handles.values().any(|h| h.ino == ino) {
                    return Err(fault("cannot reopen unlinked file"));
                }
                out.extend(u32::MAX.to_le_bytes());
                continue;
            };
            self.save_name(&mut out, p)?;
        }
        if extended {
            let aliases: u32 = self.nodes.values().map(|n| n.links.saturating_sub(1)).sum();
            out.extend(aliases.to_le_bytes());
            for (path, ino) in &self.names {
                if self.nodes.get(ino).ok_or_else(invalid)?.path.as_ref() != Some(path) {
                    out.extend(ino.to_le_bytes());
                    self.save_name(&mut out, path)?;
                }
            }
        }
        out.extend((self.handles.len() as u32).to_le_bytes());
        for (&id, h) in &self.handles {
            out.extend(id.to_le_bytes());
            out.extend(h.ino.to_le_bytes());
            out.extend([h.access as u8, h.file.is_none() as u8]);
        }
        Ok(out)
    }

    fn relative(&self, bytes: &[u8]) -> Result<PathBuf> {
        let mut path = self.root.clone();
        if !bytes.is_empty() {
            for n in std::str::from_utf8(bytes)
                .map_err(|_| invalid())?
                .split('/')
            {
                component(n).map_err(|_| invalid())?;
                if self.checked(&path).map_err(|_| invalid())? != path {
                    return Err(invalid());
                }
                path.push(n);
            }
        }
        let checked = self.entry(&path).map_err(|_| invalid())?;
        if path != checked {
            return Err(invalid());
        }
        Ok(path)
    }

    pub(super) fn reopen(&mut self, bytes: &[u8]) -> Result<()> {
        let mut d = Decoder(bytes);
        if d.boolean()? != self.ro {
            return Err(invalid());
        }
        let mut fresh = Self::new(&self.root, self.ro).map_err(io)?;
        if fresh.root != self.root {
            return Err(invalid());
        }
        fresh.capacity = self.capacity;
        fresh.nodes.clear();
        fresh.limit = self.limit;
        fresh.names.clear();
        fresh.next = d.qword()?;
        fresh.next_fh = d.qword()?;
        let raw = d.dword()?;
        let extended = raw >> 31 != 0;
        let count = (raw & 0x7fff_ffff) as usize;
        if count > self.limit || fresh.next_fh == 0 {
            return Err(invalid());
        }
        for _ in 0..count {
            let ino = d.qword()?;
            let refs = d.qword()?;
            let mode = match d.dword()? {
                u32::MAX => None,
                m @ 0..=0o7777 => Some(m),
                _ => return Err(invalid()),
            };
            let mut node = Node {
                refs,
                mode,
                ..Node::default()
            };
            if extended {
                for id in [&mut node.uid, &mut node.gid] {
                    if d.boolean()? {
                        *id = Some(d.dword()?);
                    }
                }
                if d.boolean()? {
                    let before = d.boolean()?;
                    let sec = d.qword()?;
                    let ns = d.dword()?;
                    if ns >= 1_000_000_000 {
                        return Err(invalid());
                    }
                    let span = std::time::Duration::new(sec, ns);
                    let epoch = std::time::UNIX_EPOCH;
                    node.ctime = Some(
                        if before {
                            epoch.checked_sub(span)
                        } else {
                            epoch.checked_add(span)
                        }
                        .ok_or_else(invalid)?,
                    );
                }
            }
            let n = d.dword()?;
            let path = if n == u32::MAX {
                None
            } else {
                let p = self.relative(d.slice(n as usize, 4096)?)?;
                if fresh.names.insert(p.clone(), ino).is_some() || (ino == 1) != (p == self.root) {
                    return Err(invalid());
                }
                Some(p)
            };
            node.links = u32::from(path.is_some());
            node.path = path;
            if ino == 0
                || ino >= fresh.next
                || (ino == 1 && (refs != 1 || node.path.is_none()))
                || fresh.nodes.insert(ino, node).is_some()
            {
                return Err(invalid());
            }
        }
        if extended {
            let aliases = d.dword()? as usize;
            if aliases > self.limit - fresh.names.len() {
                return Err(invalid());
            }
            for _ in 0..aliases {
                let ino = d.qword()?;
                let len = d.dword()? as usize;
                let p = self.relative(d.slice(len, 4096)?)?;
                let node = fresh.nodes.get_mut(&ino).ok_or_else(invalid)?;
                if !node
                    .path
                    .as_ref()
                    .ok_or_else(invalid)?
                    .symlink_metadata()
                    .map_err(io)?
                    .is_file()
                    || !p.symlink_metadata().map_err(io)?.is_file()
                    || fresh.names.insert(p, ino).is_some()
                {
                    return Err(invalid());
                }
                node.links += 1;
            }
        }
        let handles = d.dword()? as usize;
        if !fresh.nodes.contains_key(&1) || handles > HANDLES || d.0.len() != handles * 18 {
            return Err(invalid());
        }
        let mut last = 0;
        for _ in 0..handles {
            let id = d.qword()?;
            let ino = d.qword()?;
            let access = d.byte()?;
            let dir = d.boolean()?;
            if id <= last || id >= fresh.next_fh || access > 2 {
                return Err(invalid());
            }
            let next = fresh.next_fh;
            fresh.next_fh = id;
            fresh
                .open(ino, u32::from(access), dir)
                .map_err(|_| invalid())?;
            fresh.next_fh = next;
            last = id;
        }
        if fresh
            .nodes
            .iter()
            .any(|(&ino, n)| n.refs == 0 && !fresh.handles.values().any(|h| h.ino == ino))
        {
            return Err(invalid());
        }
        *self = fresh;
        Ok(())
    }
}
