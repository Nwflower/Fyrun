//! Mutations hold State for the entire transaction. Dirty is durable before
//! edits; newly allocated extents are durable before the header switch.
use super::*;
use crate::Qcow2SnapshotInfo;
use std::{fs::File, sync::RwLockWriteGuard};

fn encode_root(root: &[u64]) -> Result<Vec<u8>, VmmError> {
    let mut buf = zeros(root.len() * 8)?;
    for (slot, entry) in buf.as_chunks_mut::<8>().0.iter_mut().zip(root) {
        *slot = entry.to_be_bytes();
    }
    Ok(buf)
}

fn sync(file: &File) -> Result<(), VmmError> {
    file.sync_all().map_err(io_error)
}

impl State {
    fn publish_directory(&mut self, file: &File) -> Result<(), VmmError> {
        let bytes = self.snapshots.encode()?;
        let alloc = self.alloc.as_mut().ok_or_else(read_only)?;
        let offset = alloc.extent(file, &mut self.len, &bytes)?;
        sync(file)?;
        let mut header = [0; 12];
        header[..4].copy_from_slice(&(self.snapshots.entries.len() as u32).to_be_bytes());
        header[4..].copy_from_slice(&offset.to_be_bytes());
        write_all_at(file, 60, &header)?;
        sync(file)?;
        alloc.retire(self.snapshots.offset, self.snapshots.bytes)?;
        self.snapshots.offset = offset;
        self.snapshots.bytes = bytes.len() as u64;
        Ok(())
    }

    fn publish_root(&mut self, file: &File, root: Vec<u64>, size: u64) -> Result<(), VmmError> {
        let alloc = self.alloc.as_mut().ok_or_else(read_only)?;
        let new = alloc.extent(file, &mut self.len, &encode_root(&root)?)?;
        sync(file)?;
        // size, crypt_method (validated zero), l1_size and l1_table_offset.
        let mut header = [0; 24];
        header[..8].copy_from_slice(&size.to_be_bytes());
        header[12..16].copy_from_slice(&(root.len() as u32).to_be_bytes());
        header[16..].copy_from_slice(&new.to_be_bytes());
        write_all_at(file, 24, &header)?;
        sync(file)?;
        alloc.retire(self.l1_at, self.l1.len() as u64 * 8)?;
        self.l1_at = new;
        self.l1 = root;
        Ok(())
    }

    fn find(&self, label: &str, by_id: bool) -> Result<usize, VmmError> {
        let mut matches = self.snapshots.entries.iter().enumerate().filter(|(_, r)| {
            if by_id {
                r.info.id == label
            } else {
                r.info.name == label
            }
        });
        let (index, _) = matches
            .next()
            .ok_or_else(|| invalid("snapshot not found"))?;
        if matches.next().is_some() {
            return Err(invalid("ambiguous snapshot name; specify --id <id>"));
        }
        Ok(index)
    }
}

impl Qcow2Backend {
    pub fn list_snapshots(&self) -> Result<Vec<Qcow2SnapshotInfo>, VmmError> {
        let s = self.state.read().map_err(|_| invalid("state poisoned"))?;
        s.check()?;
        Ok(s.snapshots.entries.iter().map(|r| r.info.clone()).collect())
    }

    fn writable_state(&self) -> Result<RwLockWriteGuard<'_, State>, VmmError> {
        if self.caps.read_only {
            return Err(read_only());
        }
        if self.header.version != 3 {
            return Err(VmmError::Unsupported("metadata mutation requires QCOW2 v3"));
        }
        let state = self.state.write().map_err(|_| invalid("state poisoned"))?;
        state.check()?;
        Ok(state)
    }

    fn quiesce(&self, s: &mut State) -> Result<(), VmmError> {
        if let Err(e) = self.commit(s) {
            s.failed = true;
            return Err(e);
        }
        Ok(())
    }

    fn metadata_tx<T>(
        &self,
        s: &mut State,
        edit: impl FnOnce(&mut State, &File) -> Result<T, VmmError>,
    ) -> Result<T, VmmError> {
        let file = &self.image.file;
        let result = (|| {
            crate::raw::ensure_mtime_bumped(file)?;
            self.cache
                .lock()
                .map_err(|_| invalid("cache poisoned"))?
                .invalidate();
            self.begin(s)?;
            let value = edit(s, file)?;
            sync(file)?;
            self.commit(s)?;
            sync(file)?;
            Ok(value)
        })();
        if result.is_err() {
            s.failed = true;
        }
        result
    }

    /// Grow a v3 image under the same dirty/sync/deferred-free protocol
    /// used for snapshot root switches. Exclusive access keeps caps coherent.
    pub fn resize(&mut self, new_size: u64) -> Result<(), VmmError> {
        use super::header::{MAX_L1_ENTRIES, cluster_size, reserved};
        let old_size = self.header.size;
        let c = cluster_size(new_size, self.header.cluster.trailing_zeros())?;
        let needed = new_size.div_ceil(c * self.header.entries());
        if new_size < old_size {
            return Err(VmmError::Unsupported("QCOW2 shrink unsupported"));
        }
        if needed > MAX_L1_ENTRIES {
            return Err(VmmError::Unsupported("QCOW2 L1 table size"));
        }
        let mut state = self.writable_state()?;
        if new_size == old_size {
            return Ok(());
        }
        self.quiesce(&mut state)?;
        // Imported active roots may store VM state beyond the last disk L1 slot.
        let disk_slots = old_size.div_ceil(c * self.header.entries()) as usize;
        if state.l1[disk_slots..].iter().any(|&slot| slot != 0) {
            return Err(VmmError::Unsupported("QCOW2 grow over saved VM state"));
        }
        let root = if needed as usize > state.l1.len() {
            let mut root = reserved(needed as usize)?;
            root.extend_from_slice(&state.l1);
            root.resize(needed as usize, 0);
            Some(root)
        } else {
            None
        };
        let pin = state.snapshots.pin_sizes(old_size)?;
        self.metadata_tx(&mut state, |s, file| {
            if pin {
                s.publish_directory(file)?;
            }
            if let Some(root) = root {
                s.publish_root(file, root, new_size)
            } else {
                write_all_at(file, 24, &new_size.to_be_bytes())
            }
        })?;
        let geometry = (state.l1_at, state.l1.len() as u64 * 8);
        drop(state);
        (self.header.l1, self.header.l1_bytes) = geometry;
        self.header.size = new_size;
        self.caps.capacity_bytes = new_size;
        Ok(())
    }

    /// Create a disk-only snapshot. Device and RAM state are not captured.
    pub fn create_snapshot(&self, name: &str) -> Result<Qcow2SnapshotInfo, VmmError> {
        let mut state = self.writable_state()?;
        let mut record = state
            .snapshots
            .prepare(name, self.header.size, state.l1.len() as u32)?;
        self.quiesce(&mut state)?;
        state
            .alloc
            .as_ref()
            .ok_or_else(read_only)?
            .check_clone(&self.image.file, &state.l1)?;
        self.metadata_tx(&mut state, |s, file| {
            let alloc = s.alloc.as_mut().ok_or_else(read_only)?;
            alloc.refresh(file, &self.header, &mut s.len, &mut s.l1, true)?;
            let root = encode_root(&s.l1)?;
            write_all_at(file, s.l1_at, &root)?;
            record.info.l1_table_offset = alloc.extent(file, &mut s.len, &root)?;
            alloc.change_root(file, &s.l1, true)?;
            let info = record.info.clone();
            s.snapshots.entries.push(record);
            s.publish_directory(file)?;
            Ok(info)
        })
    }

    pub fn apply_snapshot(&self, name: &str) -> Result<(), VmmError> {
        self.apply_selected(name, false)
    }

    pub fn apply_snapshot_by_id(&self, id: &str) -> Result<(), VmmError> {
        self.apply_selected(id, true)
    }

    fn apply_selected(&self, name: &str, by_id: bool) -> Result<(), VmmError> {
        let mut state = self.writable_state()?;
        let index = state.find(name, by_id)?;
        let record = &state.snapshots.entries[index];
        let size = record.disk_size(self.header.size);
        if size > self.header.size || (size < self.header.size && record.info.vm_state_size != 0) {
            return Err(VmmError::Unsupported(
                "snapshot would change live disk capacity",
            ));
        }
        let mut root = record.root(&self.image.file)?;
        if size < self.header.size {
            // A pre-growth disk snapshot restores into the current capacity.
            let coverage = self.header.cluster * self.header.entries();
            root.truncate(size.div_ceil(coverage) as usize);
            root.resize(self.header.size.div_ceil(coverage) as usize, 0);
        }
        self.quiesce(&mut state)?;
        state
            .alloc
            .as_ref()
            .ok_or_else(read_only)?
            .check_clone(&self.image.file, &root)?;
        self.metadata_tx(&mut state, |s, file| {
            let alloc = s.alloc.as_mut().ok_or_else(read_only)?;
            alloc.change_root(file, &root, true)?;
            alloc.change_root(file, &s.l1, false)?;
            alloc.refresh(file, &self.header, &mut s.len, &mut root, false)?;
            s.publish_root(file, root, self.header.size)
        })
    }

    pub fn delete_snapshot(&self, name: &str) -> Result<(), VmmError> {
        self.delete_selected(name, false)
    }

    pub fn delete_snapshot_by_id(&self, id: &str) -> Result<(), VmmError> {
        self.delete_selected(id, true)
    }

    fn delete_selected(&self, name: &str, by_id: bool) -> Result<(), VmmError> {
        let mut state = self.writable_state()?;
        let index = state.find(name, by_id)?;
        self.quiesce(&mut state)?;
        self.metadata_tx(&mut state, |s, file| {
            let record = s.snapshots.entries.remove(index);
            let alloc = s.alloc.as_mut().ok_or_else(read_only)?;
            let root = record.root(file)?;
            alloc.change_root(file, &root, false)?;
            alloc.retire(record.info.l1_table_offset, root.len() as u64 * 8)?;
            alloc.refresh(file, &self.header, &mut s.len, &mut s.l1, false)?;
            write_all_at(file, s.l1_at, &encode_root(&s.l1)?)?;
            s.publish_directory(file)
        })
    }
}
