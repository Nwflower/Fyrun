//! Eager allocation refcounts, deferred frees. The writer owns the image exclusively.
use super::header::{Header, MAX_REF_TABLE, OFFSET, invalid, reserved, zeros};
use crate::{
    VmmError,
    raw::{io_error, read_exact_at, write_all_at},
};
use std::{collections::BTreeMap, fs::File};

fn host_offset(index: u64, cluster: u64) -> Result<u64, VmmError> {
    index
        .checked_mul(cluster)
        .filter(|&at| at <= OFFSET)
        .ok_or_else(|| invalid("host offset overflow"))
}

#[derive(Debug)]
pub(super) struct Block {
    pub(super) offset: u64,
    pub(super) counts: Vec<u16>,
}

#[derive(Debug)]
pub(crate) struct Allocator {
    pub(super) blocks: BTreeMap<u64, Block>,
    limit: u64,
    table_offset: u64,
    pub(super) cluster: u64,
    pub(super) stride: usize,
    hint: u64,
    // XOR of the active L2 slot addresses for each multiply referenced cluster.
    pub(super) shared: BTreeMap<u64, u64>,
    pending: BTreeMap<u64, u16>,
}

impl Allocator {
    pub fn load(file: &File, h: &Header, table: &[u64]) -> Result<Self, VmmError> {
        if h.order != 4 {
            return Err(VmmError::Unsupported("QCOW2 non-16-bit refcounts"));
        }
        let used = table.iter().filter(|&&v| v != 0).count();
        Self::check_budget(used, h.cluster)?;
        let mut bytes = zeros(h.cluster as usize)?;
        let mut blocks = BTreeMap::new();
        for (i, &offset) in table.iter().enumerate() {
            if offset == 0 {
                continue;
            }
            read_exact_at(file, offset, &mut bytes)?;
            let mut counts = reserved(bytes.len() / 2)?;
            counts.extend(
                bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .copied()
                    .map(u16::from_be_bytes),
            );
            blocks.insert(i as u64, Block { offset, counts });
        }
        Ok(Self {
            blocks,
            table_offset: h.refs,
            limit: table.len() as u64 * (h.cluster / 2),
            cluster: h.cluster,
            stride: h.stride(),
            hint: 0,
            pending: BTreeMap::new(),
            shared: BTreeMap::new(),
        })
    }

    fn check_budget(count: usize, cluster: u64) -> Result<(), VmmError> {
        if count as u64 > (128 << 20) / cluster {
            return Err(VmmError::Unsupported("QCOW2 refcount memory budget"));
        }
        Ok(())
    }

    pub fn allocated(&self) -> u64 {
        self.blocks
            .values()
            .map(|b| b.counts.iter().filter(|&&v| v != 0).count() as u64)
            .sum()
    }

    pub(super) fn slot(&self, offset: u64) -> (u64, usize) {
        let cluster_index = offset / self.cluster;
        let per = self.cluster / 2;
        (cluster_index / per, (cluster_index % per) as usize)
    }

    pub fn count(&self, offset: u64) -> Result<u16, VmmError> {
        let (key, i) = self.slot(offset);
        self.blocks
            .get(&key)
            .map(|b| b.counts[i])
            .ok_or_else(|| invalid("missing refcount block"))
    }

    /// Allocate a contiguous extent for an L1 or snapshot directory. Search
    /// existing holes first. At EOF reserve any missing refblocks immediately
    /// after the payload, including coverage for those blocks themselves.
    pub fn extent(&mut self, file: &File, len: &mut u64, bytes: &[u8]) -> Result<u64, VmmError> {
        if bytes.is_empty() {
            return Ok(0);
        }
        let c = self.cluster;
        let per = c / 2;
        let need = (bytes.len() as u64).div_ceil(c);
        let mut run = 0;
        let mut index = 0;
        let start = loop {
            let eof = (*len).div_ceil(c);
            while index < eof {
                if !self.blocks.contains_key(&(index / per)) {
                    index = (index / per + 1) * per;
                    run = 0;
                    continue;
                }
                if self.count(index * c)? == 0 {
                    run += 1;
                } else {
                    run = 0;
                }
                index += 1;
                if run == need {
                    break;
                }
            }
            if run == need {
                break index - need;
            }
            let mut end = eof + need;
            let mut missing = Vec::new();
            let mut key = eof / per;
            while key * per < end {
                if !self.blocks.contains_key(&key) {
                    missing.push(key);
                    end += 1;
                }
                key += 1;
            }
            if end > self.limit {
                self.grow(file, len)?;
                run = 0;
                index = 0;
                continue;
            }
            Self::check_budget(self.blocks.len() + missing.len(), c)?;
            let end_offset = host_offset(end, c)?;
            for (i, key) in missing.into_iter().enumerate() {
                let offset = (eof + need + i as u64) * c;
                write_all_at(file, offset, &zeros(c as usize)?)?;
                write_all_at(file, self.table_offset + 8 * key, &offset.to_be_bytes())?;
                self.blocks.insert(
                    key,
                    Block {
                        offset,
                        counts: vec![0; per as usize],
                    },
                );
            }
            for n in eof + need..end {
                self.set(file, n * c, 1)?;
            }
            *len = end_offset;
            break eof;
        };
        let offset = host_offset(start, c)?;
        write_all_at(file, offset, bytes)?;
        let padding = need * c - bytes.len() as u64;
        if padding != 0 {
            write_all_at(file, offset + bytes.len() as u64, &zeros(padding as usize)?)?;
        }
        *len = (*len).max(offset + need * c);
        for n in start..start + need {
            self.set(file, n * c, 1)?;
        }
        Ok(offset)
    }

    pub(super) fn set(&mut self, file: &File, offset: u64, value: u16) -> Result<(), VmmError> {
        let (key, i) = self.slot(offset);
        let block = self
            .blocks
            .get_mut(&key)
            .ok_or_else(|| invalid("missing refcount block"))?;
        write_all_at(file, block.offset + i as u64 * 2, &value.to_be_bytes())?;
        block.counts[i] = value;
        Ok(())
    }

    /// Fill holes before extending. The first cluster of a new coverage region
    /// contains its own refcount block, including its self-reference.
    pub fn allocate(
        &mut self,
        file: &File,
        h: &Header,
        len: &mut u64,
        bytes: &[u8],
    ) -> Result<u64, VmmError> {
        let per = h.cluster / 2;
        loop {
            if self.hint >= self.limit {
                self.grow(file, len)?;
            }
            let key = self.hint / per;
            let index = (self.hint % per) as usize;
            if !self.blocks.contains_key(&key) {
                let start = host_offset(key * per, h.cluster)?;
                Self::check_budget(self.blocks.len() + 1, h.cluster)?;
                if start == 0 {
                    return Err(invalid("refcount coverage exhausted"));
                }
                let mut new = zeros(h.cluster as usize)?;
                let mut counts = reserved(per as usize)?;
                counts.resize(per as usize, 0);
                new[1] = 1;
                write_all_at(file, start, &new)?;
                write_all_at(file, self.table_offset + 8 * key, &start.to_be_bytes())?;
                counts[0] = 1;
                self.blocks.insert(
                    key,
                    Block {
                        offset: start,
                        counts,
                    },
                );
                *len = (*len).max(start + h.cluster);
            }
            let block = self
                .blocks
                .get(&key)
                .ok_or_else(|| invalid("refcount allocation"))?;
            let Some(free) = block.counts[index..].iter().position(|&c| c == 0) else {
                self.hint = (key + 1) * per;
                continue;
            };
            let offset = host_offset(self.hint + free as u64, h.cluster)?;
            write_all_at(file, offset, bytes)?;
            self.set(file, offset, 1)?;
            self.hint = offset / h.cluster + 1;
            *len = (*len).max(offset + h.cluster);
            return Ok(offset);
        }
    }

    // Imported images may reserve a single refcount table cluster regardless
    // of virtual capacity. Place the replacement beyond the old coverage so
    // all of its metadata can be accounted for without recursive allocation.
    fn grow(&mut self, file: &File, len: &mut u64) -> Result<(), VmmError> {
        let c = self.cluster;
        let per = c / 2;
        let old_size = self.limit / per * 8;
        let size = old_size * 2;
        let start = host_offset(self.limit, c)?;
        let tables = size / c;
        let extra = tables.div_ceil(per - 1);
        let total = tables + extra;
        let end = host_offset(self.limit + total, c)?;
        if size > MAX_REF_TABLE {
            return Err(VmmError::Unsupported(
                "QCOW2 refcount table capacity exhausted",
            ));
        }
        Self::check_budget(self.blocks.len() + extra as usize, c)?;
        let mut table = zeros(size as usize)?;
        read_exact_at(file, self.table_offset, &mut table[..old_size as usize])?;
        for i in 0..extra {
            let key = old_size / 8 + i;
            let offset = start + (tables + i) * c;
            let mut counts = reserved(per as usize)?;
            counts.resize(per as usize, 0);
            let mut raw = zeros(c as usize)?;
            let used = (total - i * per).min(per) as usize;
            counts[..used].fill(1);
            for bytes in &mut raw.as_chunks_mut::<2>().0[..used] {
                bytes[1] = 1;
            }
            write_all_at(file, offset, &raw)?;
            table.as_chunks_mut::<8>().0[key as usize] = offset.to_be_bytes();
            self.blocks.insert(key, Block { offset, counts });
        }
        write_all_at(file, start, &table)?;
        file.sync_data().map_err(io_error)?;
        let mut header = [0; 12];
        header[..8].copy_from_slice(&start.to_be_bytes());
        header[8..].copy_from_slice(&(tables as u32).to_be_bytes());
        write_all_at(file, 48, &header)?;
        file.sync_data().map_err(io_error)?;
        for i in 0..old_size / c {
            self.pending.insert(self.table_offset + i * c, 0);
        }
        self.table_offset = start;
        self.limit *= 2;
        *len = (*len).max(end);
        Ok(())
    }

    pub fn move_slots(&mut self, old: u64, new: u64, bytes: &[u8]) {
        for slot in bytes.as_chunks::<8>().0.iter().step_by(self.stride) {
            let word = u64::from_be_bytes(*slot);
            if word & super::l2::COMPRESSED == 0
                && let Some(xor) = self.shared.get_mut(&(word & OFFSET))
            {
                *xor ^= old ^ new;
            }
        }
    }

    /// Deferred frees cannot be reused until their old root is unreachable.
    pub fn decrement(&mut self, offset: u64) -> Result<u16, VmmError> {
        let next = self
            .count(offset)?
            .checked_sub(1)
            .ok_or_else(|| invalid("refcount underflow"))?;
        if next != 0 {
            let (key, i) = self.slot(offset);
            self.blocks
                .get_mut(&key)
                .ok_or_else(|| invalid("missing refcount block"))?
                .counts[i] = next;
        }
        self.pending.insert(offset, next);
        Ok(next)
    }

    pub fn unlink(&mut self, offset: u64, slot: u64) -> Result<Option<u64>, VmmError> {
        let next = self.decrement(offset)?;
        if next == 0 {
            return Ok(None);
        }
        let Some(slots) = self.shared.get_mut(&offset) else {
            // The only other owners are snapshots.
            return Ok(None);
        };
        *slots ^= slot;
        if next == 1 {
            // Zero means that the only remaining mapping is inactive.
            return Ok(self.shared.remove(&offset).filter(|&slot| slot != 0));
        }
        Ok(None)
    }

    pub fn release(&mut self, file: &File) -> Result<(), VmmError> {
        while let Some((&offset, &count)) = self.pending.first_key_value() {
            self.set(file, offset, count)?;
            if count == 0 {
                self.hint = self.hint.min(offset / self.cluster);
            }
            self.pending.remove(&offset);
        }
        Ok(())
    }
}
