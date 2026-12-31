use super::header::{invalid, zeros};
use crate::{
    VmmError,
    raw::{read_exact_at, write_all_at},
};
use std::{collections::VecDeque, fs::File};

#[derive(Debug)]
struct Table {
    offset: u64,
    bytes: Vec<u8>,
    dirty: bool,
}

impl Table {
    fn flush(&mut self, file: &File) -> Result<(), VmmError> {
        if self.dirty {
            write_all_at(file, self.offset, &self.bytes)?;
            self.dirty = false;
        }
        Ok(())
    }
}

/// MRU at the front. A failed writeback leaves the dirty victim resident.
#[derive(Debug)]
pub(crate) struct Cache {
    entries: VecDeque<Table>,
    capacity: usize,
    cluster: usize,
}

impl Cache {
    pub fn new(capacity: usize, cluster: u64) -> Result<Self, VmmError> {
        if !(1..=256).contains(&capacity) {
            return Err(invalid("L2 cache capacity must be 1..=256"));
        }
        Ok(Self {
            entries: VecDeque::with_capacity(capacity),
            capacity,
            cluster: cluster as usize,
        })
    }

    fn table(&mut self, file: &File, offset: u64) -> Result<&mut Table, VmmError> {
        if let Some(index) = self.entries.iter().position(|t| t.offset == offset) {
            let hit = self
                .entries
                .remove(index)
                .ok_or_else(|| invalid("L2 cache index"))?;
            self.entries.push_front(hit);
        } else {
            if self.entries.len() == self.capacity
                && let Some(victim) = self.entries.back_mut()
            {
                // A dirty victim may become reachable through an existing L1 entry.
                // Persist its newly referenced data and refcounts before publishing it.
                if victim.dirty {
                    file.sync_data().map_err(crate::raw::io_error)?;
                    victim.flush(file)?;
                }
                self.entries.pop_back();
            }
            let mut bytes = zeros(self.cluster)?;
            read_exact_at(file, offset, &mut bytes)?;
            self.entries.push_front(Table {
                offset,
                bytes,
                dirty: false,
            });
        }
        self.entries
            .front_mut()
            .ok_or_else(|| invalid("empty L2 cache"))
    }

    pub fn invalidate(&mut self) {
        self.entries.clear();
    }

    pub fn get(&mut self, file: &File, offset: u64, index: usize) -> Result<u64, VmmError> {
        let table = self.table(file, offset)?;
        Ok(u64::from_be_bytes(table.bytes.as_chunks::<8>().0[index]))
    }

    pub fn set(
        &mut self,
        file: &File,
        offset: u64,
        index: usize,
        entry: u64,
    ) -> Result<(), VmmError> {
        let table = self.table(file, offset)?;
        table.bytes.as_chunks_mut::<8>().0[index] = entry.to_be_bytes();
        table.dirty = true;
        Ok(())
    }

    pub fn flush(&mut self, file: &File) -> Result<(), VmmError> {
        for table in &mut self.entries {
            table.flush(file)?;
        }
        Ok(())
    }
}
