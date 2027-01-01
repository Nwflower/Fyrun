//! Validate all roots as one graph. Only L2 and data may be shared, and a
//! physical cluster cannot serve both roles even with forged matching counts.
use super::alloc::Allocator;
use super::header::{COPIED, Header, OFFSET, invalid, load_entries, reserved, zeros};
use super::l2::{COMPRESSED, Entry};
use super::snap::Directory;
use crate::{
    VmmError,
    raw::{read_exact_at, write_all_at},
};
use std::{collections::BTreeMap, fs::File};
// A snapshot can share every cluster in a large disk. Only data with two
// or more *active* slots needs an XOR index for last-owner flag repair.
// One bit per tracked refcount (at most 8 MiB of bitmaps).
#[derive(Default)]
struct Aliases {
    seen: BTreeMap<u64, Vec<u64>>,
    duplicates: BTreeMap<u64, u64>,
}
impl Aliases {
    fn visit(&mut self, data: u64, c: u64) -> Result<(), VmmError> {
        let per = c / 2;
        let n = data / c;
        let index = (n % per) as usize;
        let bitmap = self
            .seen
            .entry(n / per)
            .or_insert_with(|| vec![0; (per / 64) as usize]);
        let mask = 1u64 << (index % 64);
        if bitmap[index / 64] & mask != 0 {
            self.duplicates.insert(data, 0);
            if self.duplicates.len() > 1 << 20 {
                return Err(VmmError::Unsupported("QCOW2 shared cluster budget"));
            }
        }
        bitmap[index / 64] |= mask;
        Ok(())
    }

    fn finish(
        mut self,
        file: &File,
        l1: &[u64],
        h: &Header,
    ) -> Result<BTreeMap<u64, u64>, VmmError> {
        if !self.duplicates.is_empty() {
            for table in l1.iter().map(|e| e & OFFSET).filter(|&e| e != 0) {
                for (i, slot) in load_entries(file, table, h.cluster)?
                    .into_iter()
                    .enumerate()
                    .step_by(h.stride())
                {
                    if slot & COMPRESSED == 0
                        && let Some(xor) = self.duplicates.get_mut(&(slot & OFFSET))
                    {
                        *xor ^= table + i as u64 * 8;
                    }
                }
            }
        }
        Ok(self.duplicates)
    }
}

impl Allocator {
    pub fn validate(
        &mut self,
        file: &File,
        h: &Header,
        l1: &[u64],
        len: u64,
        dir: &Directory,
        verify_compression: bool,
    ) -> Result<(), VmmError> {
        let mut left = BTreeMap::new();
        for (&key, block) in &self.blocks {
            let mut counts = reserved(block.counts.len())?;
            counts.extend_from_slice(&block.counts);
            left.insert(key, counts);
        }
        let mut claim = |offset: u64, refs: u16, exclusive: bool| -> Result<(), VmmError> {
            let (key, i) = self.slot(offset);
            let count = &mut left
                .get_mut(&key)
                .ok_or_else(|| invalid("missing refcount"))?[i];
            if *count < refs || (exclusive && *count != refs) {
                return Err(invalid("aliased or unallocated metadata/data"));
            }
            *count -= refs;
            Ok(())
        };
        claim(0, 1, true)?;
        for (offset, size) in [
            (h.l1, h.l1_bytes),
            (h.refs, h.ref_bytes),
            (dir.offset, dir.bytes),
        ]
        .into_iter()
        .chain(
            dir.entries
                .iter()
                .map(|r| (r.info.l1_table_offset, u64::from(r.info.l1_size) * 8)),
        ) {
            for i in 0..size.div_ceil(h.cluster) {
                claim(offset + i * h.cluster, 1, true)?;
            }
        }
        for block in self.blocks.values() {
            claim(block.offset, 1, true)?;
        }
        // Collect offsets compactly. Bit 0 tags the one active root.
        let total = l1.len()
            + dir
                .entries
                .iter()
                .map(|r| r.info.l1_size as usize)
                .sum::<usize>();
        let mut tables = reserved(total)?;
        let mut add_root = |root: &[u64], active: bool| -> Result<(), VmmError> {
            let start = tables.len();
            for &entry in root.iter().filter(|&&e| e != 0) {
                let table = h.descriptor(entry, false, len)?;
                if active && entry & COPIED != 0 && self.count(table)? > 1 {
                    return Err(invalid("shared L2 marked copied"));
                }
                tables.push(table | u64::from(active));
            }
            tables[start..].sort_unstable();
            if tables[start..].windows(2).any(|pair| pair[0] == pair[1]) {
                return Err(invalid("duplicate L2 in one root"));
            }
            Ok(())
        };
        add_root(l1, true)?;
        for record in &dir.entries {
            add_root(&record.root(file)?, false)?;
        }
        tables.sort_unstable();
        let groups = || tables.chunk_by(|a, b| a & OFFSET == b & OFFSET);
        for group in groups() {
            claim(group[0] & OFFSET, group.len() as u16, true)?;
        }
        let mut aliases = Aliases::default();
        for group in groups() {
            let table = group[0] & OFFSET;
            let active = group[group.len() - 1] & 1 != 0;
            let refs = group.len() as u16;
            for words in load_entries(file, table, h.cluster)?.chunks(h.stride()) {
                let entry = Entry::from_words(words);
                entry.validate(h, len)?;
                for host in entry.hosts(h.cluster) {
                    claim(host, refs, false)?;
                }
                if verify_compression && entry.compressed() {
                    entry.inflate(h.cluster, len, |at, buf| read_exact_at(file, at, buf))?;
                }
                let data = entry.host();
                if data != 0 && active && self.count(data)? > 1 {
                    if entry.word & COPIED != 0 {
                        return Err(invalid("shared data marked copied"));
                    }
                    aliases.visit(data, h.cluster)?;
                }
            }
        }
        if left.values().flatten().any(|&count| count != 0) {
            return Err(invalid("unreachable refcounts"));
        }
        self.shared = aliases.finish(file, l1, h)?;
        Ok(())
    }

    // Each new mapping already occurs at least once in the source graph.
    // Only counts above half the u16 range can overflow during cloning.
    pub fn check_clone(&self, file: &File, root: &[u64]) -> Result<(), VmmError> {
        if !self
            .blocks
            .values()
            .any(|block| block.counts.iter().any(|&n| n > u16::MAX / 2))
        {
            return Ok(());
        }
        let mut high = BTreeMap::new();
        for table in root.iter().map(|e| e & OFFSET).filter(|&e| e != 0) {
            // One L2 per root, at most 1024 snapshots. Only data may saturate.
            for data in load_entries(file, table, self.cluster)?
                .chunks(self.stride)
                .flat_map(|words| Entry::from_words(words).hosts(self.cluster))
            {
                let count = self.count(data)?;
                if count > u16::MAX / 2 {
                    let value = high.entry(data).or_insert(count);
                    *value = value
                        .checked_add(1)
                        .ok_or_else(|| invalid("snapshot refcount overflow"))?;
                }
            }
        }
        Ok(())
    }

    pub fn change_root(&mut self, file: &File, root: &[u64], add: bool) -> Result<(), VmmError> {
        let cluster = self.cluster;
        let stride = self.stride;
        let mut change = |at: u64| -> Result<(), VmmError> {
            if add {
                let count = self
                    .count(at)?
                    .checked_add(1)
                    .ok_or_else(|| invalid("snapshot refcount overflow"))?;
                self.set(file, at, count)?;
            } else {
                self.decrement(at)?;
            }
            Ok(())
        };
        for &entry in root {
            let table = entry & OFFSET;
            if table == 0 {
                continue;
            }
            change(table)?;
            for data in load_entries(file, table, cluster)?
                .chunks(stride)
                .flat_map(|words| Entry::from_words(words).hosts(cluster))
            {
                change(data)?;
            }
        }
        Ok(())
    }

    pub fn retire(&mut self, offset: u64, size: u64) -> Result<(), VmmError> {
        for i in 0..size.div_ceil(self.cluster) {
            self.decrement(offset + i * self.cluster)?;
        }
        Ok(())
    }

    /// Before sharing, clear COPIED on the current exclusive tables. On
    /// restore an imported inactive table may have stale hints: privatize
    /// that table before repairing it. Never edit a multiply referenced L2.
    pub fn refresh(
        &mut self,
        file: &File,
        h: &Header,
        len: &mut u64,
        root: &mut [u64],
        sharing: bool,
    ) -> Result<(), VmmError> {
        let mut aliases = Aliases::default();
        for entry in root.iter_mut() {
            let mut table = *entry & OFFSET;
            if table == 0 {
                continue;
            }
            let mut bytes = zeros(self.cluster as usize)?;
            read_exact_at(file, table, &mut bytes)?;
            let mut changed = false;
            for slot in bytes.as_chunks_mut::<8>().0.iter_mut().step_by(h.stride()) {
                let old = u64::from_be_bytes(*slot);
                if old & COMPRESSED != 0 {
                    continue;
                }
                let data = old & OFFSET;
                if data == 0 {
                    continue;
                }
                let shared = self.count(data)? > 1;
                if shared {
                    aliases.visit(data, h.cluster)?;
                }
                let new = if sharing || shared {
                    old & !COPIED
                } else {
                    old | COPIED
                };
                if new != old {
                    *slot = new.to_be_bytes();
                    changed = true;
                }
            }
            if changed {
                if self.count(table)? == 1 {
                    write_all_at(file, table, &bytes)?;
                } else {
                    self.decrement(table)?;
                    table = self.allocate(file, h, len, &bytes)?;
                }
            }
            *entry = if sharing || self.count(table)? > 1 {
                table
            } else {
                table | COPIED
            };
        }
        self.shared = aliases.finish(file, root, h)?;
        Ok(())
    }
}
