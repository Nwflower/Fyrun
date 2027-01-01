use super::*;

impl Qcow2Backend {
    pub(super) fn update(
        &self,
        s: &mut State,
        at: u64,
        n: u64,
        src: Option<&[u8]>,
    ) -> Result<(), VmmError> {
        let (i, mut table, j, old) = self.mapping(s, at)?;
        let h = &self.header;
        let c = h.cluster;
        let start = at - at % c;
        let whole = at == start && n == (h.size - start).min(c);
        let host = old.host();
        if src.is_none()
            && host == 0
            && !old.compressed()
            && (old.kind(h, at) == Kind::Zero && n <= old.run(h, at) || self.backing.is_none())
        {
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
        let bitmap = if h.extended() {
            updated_bitmap(h, old, at, n, src.is_none(), self.backing.is_some())
        } else {
            0
        };
        let word = if h.extended() && bitmap as u32 == 0 {
            0
        } else if !h.extended()
            && src.is_none()
            && whole
            && (h.version == 3 || self.backing.is_none())
        {
            if self.backing.is_some() { ZERO } else { 0 }
        } else {
            let mut buf;
            let payload = if let Some(bytes) = src.filter(|b| b.len() == c as usize) {
                bytes
            } else {
                buf = zeros(c as usize)?;
                if !whole {
                    if !h.extended() || old.compressed() {
                        self.read_part(s, old, start, &mut buf)?;
                    } else {
                        // Copy only live units. Untouched holes must keep inheriting
                        // future backing changes, even across a shared-cluster CoW.
                        for (k, unit) in buf.chunks_mut(h.unit() as usize).enumerate() {
                            let pos = start + k as u64 * h.unit();
                            if bitmap & (1 << k) != 0 && (pos < at || pos + h.unit() > at + n) {
                                self.read_run(s, old, pos, unit)?;
                            }
                        }
                    }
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
        cache.set(file, table, j, word)?;
        if h.extended() {
            cache.set(file, table, j + 1, bitmap)?;
        }
        if old.compressed() {
            let alloc = s.alloc.as_mut().ok_or_else(read_only)?;
            for offset in old.hosts(c) {
                alloc.decrement(offset)?;
            }
        }
        if host != 0
            && host != word & OFFSET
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
}

fn updated_bitmap(h: &Header, old: Entry, at: u64, n: u64, discard: bool, backed: bool) -> u64 {
    let mut bitmap = if old.compressed() {
        u32::MAX as u64
    } else {
        old.bitmap
    };
    let unit = h.unit();
    let first = at % h.cluster / unit;
    let last = (at % h.cluster + n - 1) / unit;
    for i in first..=last {
        let bit = 1u64 << i;
        let pos = at - at % h.cluster + i * unit;
        bitmap &= !(bit | bit << 32);
        if discard && pos >= at && (pos + unit).min(h.size) <= at + n {
            if backed {
                bitmap |= bit << 32;
            }
        } else {
            bitmap |= bit;
        }
    }
    bitmap
}
