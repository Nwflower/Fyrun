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
mod l2;
mod map;
use map::Mapped;
mod update;
use l2::{Entry, Kind};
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
    /// Every image of the chain must lie inside one of these directories.
    WithinRoots(Vec<PathBuf>),
}

#[derive(Default)]
pub(crate) struct Chain {
    pub roots: Option<Vec<PathBuf>>,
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
    backing: Option<Box<dyn Mapped>>,
    state: RwLock<State>,
    cache: Mutex<Cache>,
    _lock: crate::ImageLock,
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

    /// Opt in to parent components only within caller-selected canonical roots.
    pub fn open_with_backing_policy(
        path: impl AsRef<Path>,
        writable: bool,
        policy: BackingPolicy,
    ) -> Result<Self, VmmError> {
        let mut chain = Chain::default();
        if let BackingPolicy::WithinRoots(mut roots) = policy {
            for root in &mut roots {
                *root = root.canonicalize().map_err(io_error)?;
                if !root.is_dir() {
                    return Err(invalid("backing root must be a directory"));
                }
            }
            chain.roots = Some(roots);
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
            .roots
            .as_ref()
            .is_some_and(|roots| !roots.iter().any(|root| absolute.starts_with(root)))
        {
            return Err(invalid("image outside permitted backing root"));
        }
        if chain.paths.len() >= 16 || chain.paths.contains(&absolute) {
            return Err(invalid("backing cycle or depth limit"));
        }
        chain.paths.push(absolute);
        let (file, len) = open_image(path, writable)?;
        let lock = crate::ImageLock::acquire_for_file(&file, path, writable)?;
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
            allocator.validate(&file, &h, &l1, len, &snapshots, false)?;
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
            _lock: lock,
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

    fn mapping(&self, state: &State, guest: u64) -> Result<(usize, u64, usize, Entry), VmmError> {
        let c = self.header.cluster;
        let n = guest / c;
        let i = (n / self.header.entries()) as usize;
        let j = (n % self.header.entries()) as usize * self.header.stride();
        let table = state.l1[i] & OFFSET;
        if table == 0 {
            return Ok((i, table, j, Entry::default()));
        }
        let mut cache = self.cache.lock().map_err(|_| invalid("cache poisoned"))?;
        let entry = Entry {
            word: cache.get(&self.image.file, table, j)?,
            bitmap: if self.header.extended() {
                cache.get(&self.image.file, table, j + 1)?
            } else {
                0
            },
        };
        entry.validate(&self.header, state.len)?;
        for host in entry.hosts(c) {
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
        }
        Ok((i, table, j, entry))
    }

    fn read_part(
        &self,
        state: &State,
        entry: Entry,
        mut guest: u64,
        mut dst: &mut [u8],
    ) -> Result<(), VmmError> {
        let c = self.header.cluster;
        if entry.compressed() {
            let data = entry.inflate(c, state.len, |at, buf| self.image.read(at, buf))?;
            let pos = (guest % c) as usize;
            dst.copy_from_slice(&data[pos..pos + dst.len()]);
            return Ok(());
        }
        while !dst.is_empty() {
            let n = dst.len().min(entry.run(&self.header, guest) as usize);
            let (part, rest) = dst.split_at_mut(n);
            self.read_run(state, entry, guest, part)?;
            guest += n as u64;
            dst = rest;
        }
        Ok(())
    }

    fn read_run(
        &self,
        state: &State,
        entry: Entry,
        guest: u64,
        dst: &mut [u8],
    ) -> Result<(), VmmError> {
        let kind = entry.kind(&self.header, guest);
        if kind == Kind::Zero {
            dst.fill(0);
        } else if kind == Kind::Data {
            let host = entry.host();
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
            write_all_at(
                &self.image.file,
                72,
                &(self.header.features | 1).to_be_bytes(),
            )?;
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
                let pos = entry.host() + at % c;
                if entry.word & COPIED != 0
                    && entry.kind(&self.header, at) == Kind::Data
                    && n <= entry.run(&self.header, at)
                    && pos + n <= state.len
                    && state
                        .alloc
                        .as_ref()
                        .ok_or_else(read_only)?
                        .count(entry.host())?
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
            write_all_at(file, 72, &self.header.features.to_be_bytes())?;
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
    fn snapshot_binding(&self) -> Result<Option<Vec<fyrun_types::DiskLayerBinding>>, VmmError> {
        let mut layers = Vec::new();
        if self.collect_layers(&mut layers)? {
            Ok(Some(layers))
        } else {
            Ok(None)
        }
    }
    fn bump_modified_before_run(&self) -> Result<(), VmmError> {
        if self.caps.read_only {
            return Ok(());
        }
        crate::raw::ensure_mtime_bumped(&self.image.file)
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
