use crate::{
    BlockBackend, BlockCaps, DiskFormat, VmmError, check_range, image_caps,
    raw::{ImageFile, io_error, open_image, write_all_at},
    read_only,
};
use alloc::Allocator;
use cache::Cache;
use header::{COPIED, Header, OFFSET, ZERO, invalid, zeros};
use img::open_backing;
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::{Mutex, RwLock},
};

mod alloc;
mod cache;
mod compact;
mod graph;
pub(crate) mod header;
pub mod img;
pub(crate) mod snap;
mod snapshot_ops;

struct State {
    snapshots: snap::Directory,
    l1_at: u64,
    len: u64,
    l1: Vec<u64>,
    // Read-only opens validate data descriptors lazily against this sorted index.
    metadata: Vec<u64>,
    alloc: Option<Allocator>,
    changed: BTreeSet<usize>,
    dirty: bool,
    failed: bool,
}

/// Untrusted images are confined to each overlay's directory by default.
#[derive(Debug, Default, Clone)]
pub enum BackingPolicy {
    #[default]
    OverlayDirectory,
    WithinRoot(PathBuf),
}

#[derive(Default)]
pub(crate) struct Chain {
    pub root: Option<PathBuf>,
    pub offline: bool,
    pub paths: Vec<PathBuf>,
    index_bytes: usize,
}

impl State {
    fn check(&self) -> Result<(), VmmError> {
        if self.failed {
            return Err(invalid("writer failed; check image before reopening"));
        }
        Ok(())
    }
}

pub struct Qcow2Backend {
    image: ImageFile,
    caps: BlockCaps,
    header: Header,
    backing: Option<Box<dyn BlockBackend>>,
    state: RwLock<State>,
    cache: Mutex<Cache>,
}

impl std::fmt::Debug for Qcow2Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Qcow2Backend")
            .field("header", &self.header)
            .field("caps", &self.caps)
            .finish_non_exhaustive()
    }
}

impl Qcow2Backend {
    pub fn cluster_size(&self) -> u64 {
        self.header.cluster
    }
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self, VmmError> {
        Self::open(path.as_ref(), false, 64, &mut Chain::default())
    }
    pub fn open_read_write(path: impl AsRef<Path>) -> Result<Self, VmmError> {
        Self::open_read_write_with_cache(path, 64)
    }
    pub fn open_read_write_with_cache(
        path: impl AsRef<Path>,
        capacity: usize,
    ) -> Result<Self, VmmError> {
        Self::open(path.as_ref(), true, capacity, &mut Chain::default())
    }

    /// Offline tools accept an unpadded final snapshot name at exact EOF,
    /// as emitted by qemu-img. The regular VM open path stays strict.
    pub fn open_for_maintenance(path: impl AsRef<Path>, writable: bool) -> Result<Self, VmmError> {
        let mut chain = Chain {
            offline: true,
            ..Chain::default()
        };
        Self::open(path.as_ref(), writable, 64, &mut chain)
    }

    /// Opt in to parent components only within a caller-selected canonical root.
    pub fn open_with_backing_policy(
        path: impl AsRef<Path>,
        writable: bool,
        policy: BackingPolicy,
    ) -> Result<Self, VmmError> {
        let mut chain = Chain::default();
        if let BackingPolicy::WithinRoot(root) = policy {
            let root = root.canonicalize().map_err(io_error)?;
            if !root.is_dir() {
                return Err(invalid("backing root must be a directory"));
            }
            chain.root = Some(root);
        }
        Self::open(path.as_ref(), writable, 64, &mut chain)
    }

    pub(crate) fn open(
        path: &Path,
        writable: bool,
        capacity: usize,
        chain: &mut Chain,
    ) -> Result<Self, VmmError> {
        let absolute = path.canonicalize().map_err(io_error)?;
        if chain
            .root
            .as_ref()
            .is_some_and(|root| !absolute.starts_with(root))
        {
            return Err(invalid("image outside permitted backing root"));
        }
        if chain.paths.len() >= 16 || chain.paths.contains(&absolute) {
            return Err(invalid("backing cycle or depth limit"));
        }
        chain.paths.push(absolute);
        let (file, len) = open_image(path, writable)?;
        let h = Header::read(&file, len, writable)?;
        let caps = image_caps(DiskFormat::Qcow2V3, h.size, 512, writable)?;
        let capacity = if chain.paths.len() > 1 {
            capacity.min((8 << 20) / h.cluster as usize)
        } else {
            capacity
        };
        let cache = Mutex::new(Cache::new(capacity, h.cluster)?);
        let tables = h.tables(&file, len)?;
        let l1 = tables.l1;
        let snapshots = snap::Directory::read(&file, &h, len, chain.offline)?;
        let (alloc, metadata) = if writable || h.snapshots != 0 {
            drop(tables.metadata);
            let mut allocator = Allocator::load(&file, &h, &tables.refs)?;
            allocator.validate(&file, &h, &l1, len, &snapshots)?;
            (writable.then_some(allocator), Vec::new())
        } else {
            (None, tables.metadata)
        };
        drop(tables.refs);
        chain.index_bytes += (l1.len() + metadata.len()) * 8 + snapshots.bytes as usize;
        if chain.index_bytes > 128 << 20 {
            return Err(VmmError::Unsupported("QCOW2 backing chain index budget"));
        }
        let backing = h
            .backing
            .as_ref()
            .map(|name| open_backing(path, name, h.format, chain))
            .transpose()?;
        if writable {
            h.clear_autoclear(&file)?;
        }
        let l1_at = h.l1;
        Ok(Self {
            image: ImageFile::new(file, writable),
            caps,
            header: h,
            backing,
            cache,
            state: RwLock::new(State {
                len,
                l1_at,
                snapshots,
                l1,
                metadata,
                alloc,
                changed: BTreeSet::new(),
                dirty: false,
                failed: false,
            }),
        })
    }

    fn mapping(&self, state: &State, guest: u64) -> Result<(usize, u64, usize, u64), VmmError> {
        let c = self.header.cluster;
        let n = guest / c;
        let i = (n / (c / 8)) as usize;
        let j = (n % (c / 8)) as usize;
        let table = state.l1[i] & OFFSET;
        let entry = if table == 0 {
            0
        } else {
            let value = self
                .cache
                .lock()
                .map_err(|_| invalid("cache poisoned"))?
                .get(&self.image.file, table, j)?;
            let host = self.header.descriptor(value, true, state.len)?;
            if host == table
                || (host != 0
                    && state.alloc.is_none()
                    && state.snapshots.entries.is_empty()
                    && ((state.l1_at..state.l1_at + self.header.l1_bytes).contains(&host)
                        || (self.header.refs..self.header.refs + self.header.ref_bytes)
                            .contains(&host)
                        || state.metadata.binary_search(&host).is_ok()))
            {
                return Err(invalid("data overlaps metadata"));
            }
            value
        };
        Ok((i, table, j, entry))
    }

    fn read_part(
        &self,
        state: &State,
        entry: u64,
        guest: u64,
        dst: &mut [u8],
    ) -> Result<(), VmmError> {
        let host = entry & OFFSET;
        if entry & ZERO != 0 {
            dst.fill(0);
            return Ok(());
        }
        if host != 0 {
            let at = host + guest % self.header.cluster;
            // Only the final physical data cluster can have a short tail.
            let n = dst.len().min(state.len.saturating_sub(at) as usize);
            self.image.read(at, &mut dst[..n])?;
            dst[n..].fill(0);
        } else if let Some(base) = &self.backing {
            let n = dst
                .len()
                .min(base.caps().capacity_bytes.saturating_sub(guest) as usize);
            if n != 0 {
                base.read_at(guest, &mut dst[..n])?;
            }
            dst[n..].fill(0);
        } else {
            dst.fill(0);
        }
        Ok(())
    }

    fn begin(&self, state: &mut State) -> Result<(), VmmError> {
        if !state.dirty && self.header.version == 3 {
            write_all_at(&self.image.file, 72, &1u64.to_be_bytes())?;
            self.image.file.sync_data().map_err(io_error)?;
        }
        state.dirty = true;
        Ok(())
    }

    fn modify(&self, offset: u64, len: u64, src: Option<&[u8]>) -> Result<(), VmmError> {
        if self.caps.read_only {
            return Err(read_only());
        }
        check_range(self.caps, offset, len)?;
        let mut done = 0;
        while done < len {
            let at = offset + done;
            let c = self.header.cluster;
            let n = (len - done).min(c - at % c);
            let part = src.map(|b| &b[done as usize..(done + n) as usize]);
            if let Some(data) = part {
                // Existing exclusive mappings can be written in parallel while the
                // shared state guard prevents TRIM, reallocation or a racing flush.
                let state = self.state.read().map_err(|_| invalid("state poisoned"))?;
                state.check()?;
                let (_, _, _, entry) = self.mapping(&state, at)?;
                let pos = (entry & OFFSET) + at % c;
                if entry & COPIED != 0
                    && entry & ZERO == 0
                    && pos + n <= state.len
                    && state
                        .alloc
                        .as_ref()
                        .ok_or_else(read_only)?
                        .count(entry & OFFSET)?
                        == 1
                {
                    self.image.write(pos, data)?;
                    done += n;
                    continue;
                }
            }
            let mut state = self.state.write().map_err(|_| invalid("state poisoned"))?;
            state.check()?;
            if let Err(e) = self.update(&mut state, at, n, part) {
                state.failed = true;
                return Err(e);
            }
            done += n;
        }
        Ok(())
    }

    fn update(&self, s: &mut State, at: u64, n: u64, src: Option<&[u8]>) -> Result<(), VmmError> {
        let (i, mut table, j, old) = self.mapping(s, at)?;
        let h = &self.header;
        let c = h.cluster;
        let start = at - at % c;
        let whole = at == start && n == (h.size - start).min(c);
        let host = old & OFFSET;
        if src.is_none() && host == 0 && (old & ZERO != 0 || self.backing.is_none()) {
            return Ok(());
        }
        self.begin(s)?;
        let file = &self.image.file;
        let alloc = s.alloc.as_mut().ok_or_else(read_only)?;
        if table == 0 || alloc.count(table)? > 1 {
            let mut bytes = zeros(c as usize)?;
            let old_table = table;
            if old_table != 0 {
                // Shared tables are clean and immutable. Copying a table moves
                // the active slots without adding any references to their data.
                crate::raw::read_exact_at(file, old_table, &mut bytes)?;
            }
            table = alloc.allocate(file, h, &mut s.len, &bytes)?;
            if old_table != 0 {
                alloc.move_slots(old_table, table, &bytes);
                alloc.decrement(old_table)?;
            }
            s.l1[i] = table | COPIED;
            s.changed.insert(i);
        }
        let new = if src.is_none() && whole && (h.version == 3 || self.backing.is_none()) {
            if self.backing.is_some() { ZERO } else { 0 }
        } else {
            let mut buf;
            let payload = if let Some(bytes) = src.filter(|b| b.len() == c as usize) {
                bytes
            } else {
                buf = zeros(c as usize)?;
                if !whole {
                    self.read_part(s, old, start, &mut buf)?;
                }
                let part = &mut buf[(at - start) as usize..(at - start + n) as usize];
                if let Some(bytes) = src {
                    part.copy_from_slice(bytes);
                } else {
                    part.fill(0);
                }
                &buf
            };
            let alloc = s.alloc.as_mut().ok_or_else(read_only)?;
            if host != 0 && alloc.count(host)? == 1 {
                write_all_at(file, host, payload)?;
                s.len = s.len.max(host + c);
                host | COPIED
            } else {
                alloc.allocate(file, h, &mut s.len, payload)? | COPIED
            }
        };
        let mut cache = self.cache.lock().map_err(|_| invalid("cache poisoned"))?;
        cache.set(file, table, j, new)?;
        if host != 0
            && host != new & OFFSET
            && let Some(slot) = s
                .alloc
                .as_mut()
                .ok_or_else(read_only)?
                .unlink(host, table + j as u64 * 8)?
        {
            let other = slot - slot % c;
            let index = ((slot % c) / 8) as usize;
            let value = cache.get(file, other, index)?;
            cache.set(file, other, index, value | COPIED)?;
        }
        Ok(())
    }

    fn commit(&self, s: &mut State) -> Result<(), VmmError> {
        let file = &self.image.file;
        let sync = || file.sync_data().map_err(io_error);
        sync()?;
        if !s.dirty {
            return Ok(());
        }
        self.cache
            .lock()
            .map_err(|_| invalid("cache poisoned"))?
            .flush(file)?;
        sync()?;
        for &i in &s.changed {
            write_all_at(file, s.l1_at + i as u64 * 8, &s.l1[i].to_be_bytes())?;
        }
        sync()?;
        s.alloc.as_mut().ok_or_else(read_only)?.release(file)?;
        sync()?;
        if self.header.version == 3 {
            write_all_at(file, 72, &0u64.to_be_bytes())?;
            sync()?;
        }
        s.changed.clear();
        s.dirty = false;
        Ok(())
    }
}

impl BlockBackend for Qcow2Backend {
    fn caps(&self) -> BlockCaps {
        self.caps
    }
    fn read_at(&self, mut offset: u64, mut dst: &mut [u8]) -> Result<(), VmmError> {
        check_range(self.caps, offset, dst.len() as u64)?;
        let state = self.state.read().map_err(|_| invalid("state poisoned"))?;
        state.check()?;
        while !dst.is_empty() {
            let c = self.header.cluster;
            let count = dst.len().min((c - offset % c) as usize);
            let (_, _, _, entry) = self.mapping(&state, offset)?;
            let (part, rest) = dst.split_at_mut(count);
            self.read_part(&state, entry, offset, part)?;
            offset += count as u64;
            dst = rest;
        }
        Ok(())
    }
    fn write_at(&self, at: u64, src: &[u8]) -> Result<(), VmmError> {
        self.modify(at, src.len() as u64, Some(src))
    }
    fn discard(&self, at: u64, len: u64) -> Result<(), VmmError> {
        self.modify(at, len, None)
    }
    fn flush(&self) -> Result<(), VmmError> {
        if self.caps.read_only {
            return Ok(());
        }
        let mut state = self.state.write().map_err(|_| invalid("state poisoned"))?;
        state.check()?;
        let result = self.commit(&mut state);
        if result.is_err() {
            state.failed = true;
        }
        result
    }
}

impl Drop for Qcow2Backend {
    fn drop(&mut self) {
        if let Err(e) = self.flush() {
            eprintln!("fyrun-storage: QCOW2 close: {e:?}");
        }
    }
}

/// Read-only compatibility wrapper preserving the Storage error category for unsupported images.
#[derive(Debug)]
pub struct Qcow2ReadBackend(Qcow2Backend);

fn legacy_error(e: VmmError) -> VmmError {
    match e {
        VmmError::Unsupported(reason) => invalid(reason),
        other => other,
    }
}

impl Qcow2ReadBackend {
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self, VmmError> {
        Qcow2Backend::open_read_only(path)
            .map(Self)
            .map_err(legacy_error)
    }
}
impl BlockBackend for Qcow2ReadBackend {
    fn caps(&self) -> BlockCaps {
        self.0.caps()
    }
    fn read_at(&self, at: u64, dst: &mut [u8]) -> Result<(), VmmError> {
        self.0.read_at(at, dst).map_err(legacy_error)
    }
    fn write_at(&self, _: u64, _: &[u8]) -> Result<(), VmmError> {
        Err(read_only())
    }
    fn discard(&self, _: u64, _: u64) -> Result<(), VmmError> {
        Err(read_only())
    }
    fn flush(&self) -> Result<(), VmmError> {
        Ok(())
    }
}
