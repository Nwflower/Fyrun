use crate::{
    caps::Host,
    ffi::{Prefault, Region},
    ioctl as k,
};
use std::{collections::HashMap, fs::File};
use vmm_contracts::{HostMapping, MappingToken, VmmError};

const PAGE: u64 = 4096;
pub(crate) const IDENTITY: u64 = 0xfefd_0000;
pub(crate) const TSS: u64 = IDENTITY + PAGE;

fn reserved(gpa: u64, end: u64) -> bool {
    gpa < TSS + 3 * PAGE && end > IDENTITY
}

fn invalid(msg: &str) -> VmmError {
    VmmError::MemoryMap(msg.into())
}
struct Slot {
    region: Region,
    pending: Vec<u64>,
    scratch: Vec<u64>,
}

impl Slot {
    fn check(&self, offset: u64, len: u64) -> Result<(), VmmError> {
        if len == 0
            || (offset | len) & (PAGE - 1) != 0
            || offset
                .checked_add(len)
                .is_none_or(|end| end > self.region.size)
        {
            return Err(invalid(
                "expected a non-empty, aligned subrange of the slot",
            ));
        }
        Ok(())
    }

    fn unmap(&self, fd: &File) -> Result<(), VmmError> {
        k::map(
            fd,
            &mut Region {
                size: 0,
                ..self.region
            },
        )?;
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct MemoryTable {
    slots: HashMap<MappingToken, Slot>,
    free: Vec<u32>,
    next: u64,
}

impl MemoryTable {
    pub fn map(&mut self, h: &Host, gpa: u64, m: HostMapping) -> Result<MappingToken, VmmError> {
        let len = m.byte_len;
        let host = m.host_ptr as u64;
        if host == 0
            || len == 0
            || (host | gpa | len) & (PAGE - 1) != 0
            || host.checked_add(len).is_none()
        {
            return Err(invalid("invalid host address, GPA or size"));
        }
        if !m.prot.read || (!m.prot.write && !h.readonly) {
            return Err(VmmError::Unsupported("KVM slot protection"));
        }
        let end = gpa
            .checked_add(len)
            .ok_or_else(|| invalid("GPA overflow"))?;
        if reserved(gpa, end)
            || self
                .slots
                .values()
                .any(|s| gpa < s.region.gpa + s.region.size && end > s.region.gpa)
        {
            return Err(invalid(
                "GPA overlaps a mapping or reserved TSS/identity pages",
            ));
        }
        let slot = self.free.last().copied().unwrap_or(self.slots.len() as u32);
        if slot >= h.slots {
            return Err(invalid("no free memory slot"));
        }
        let flags = u32::from(m.track_dirty) | (u32::from(!m.prot.write) << 1);
        let mut region = Region {
            slot,
            flags,
            gpa,
            size: len,
            host,
        };
        let words = if m.track_dirty {
            (len / PAGE).div_ceil(64) as usize
        } else {
            0
        };
        let bitmap = || -> Result<Vec<u64>, VmmError> {
            let mut v = Vec::new();
            v.try_reserve_exact(words)
                .map_err(|e| invalid(&e.to_string()))?;
            v.resize(words, 0);
            Ok(v)
        };
        self.next = self
            .next
            .checked_add(1)
            .ok_or_else(|| invalid("mapping tokens exhausted"))?;
        let token = MappingToken(self.next);
        let entry = Slot {
            region,
            pending: bitmap()?,
            scratch: bitmap()?,
        };
        k::map(&h.vm, &mut region)?;
        self.free.pop();
        self.slots.insert(token, entry);
        Ok(token)
    }

    fn slot(&mut self, t: MappingToken) -> Result<&mut Slot, VmmError> {
        self.slots
            .get_mut(&t)
            .ok_or_else(|| invalid("unknown mapping"))
    }

    pub fn unmap(&mut self, fd: &File, t: MappingToken) -> Result<(), VmmError> {
        let s = self.slot(t)?;
        s.unmap(fd)?;
        let slot = s.region.slot;
        self.free.push(slot);
        self.slots.remove(&t);
        Ok(())
    }

    pub fn query(
        &mut self,
        fd: &File,
        t: MappingToken,
        offset: u64,
        len: u64,
        out: &mut [u64],
    ) -> Result<(), VmmError> {
        let s = self.slot(t)?;
        s.check(offset, len)?;
        let pages = (len / PAGE) as usize;
        if s.pending.is_empty() || out.len() < pages.div_ceil(64) {
            return Err(invalid("dirty logging disabled or bitmap too short"));
        }
        s.scratch.fill(0);
        k::dirty(fd, &s.region, &mut s.scratch)?;
        for (pending, bits) in s.pending.iter_mut().zip(&s.scratch) {
            *pending |= *bits;
        }
        extract(&mut s.pending, (offset / PAGE) as usize, pages, out);
        Ok(())
    }

    pub fn prefault(
        &mut self,
        t: MappingToken,
        offset: u64,
        len: u64,
        vcpu: Option<&File>,
    ) -> Result<(), VmmError> {
        let s = self.slot(t)?;
        s.check(offset, len)?;
        if let Some(fd) = vcpu {
            let mut arg = Prefault {
                gpa: s.region.gpa + offset,
                size: len,
                ..Default::default()
            };
            while arg.size != 0 {
                let before = arg.size;
                k::prefault(fd, &mut arg)?;
                if arg.size >= before {
                    return Err(invalid("KVM_PRE_FAULT_MEMORY made no progress"));
                }
            }
        }
        Ok(())
    }
}

// Consume a fragment at a time, crossing neither a source nor destination word boundary.
fn extract(source: &mut [u64], start: usize, pages: usize, out: &mut [u64]) {
    out.fill(0);
    let mut n = 0;
    while n < pages {
        let bit = (start + n) % 64;
        let shift = n % 64;
        let count = (pages - n).min(64 - bit).min(64 - shift);
        let mask = u64::MAX >> (64 - count);
        let word = &mut source[(start + n) / 64];
        out[n / 64] |= ((*word >> bit) & mask) << shift;
        *word &= !(mask << bit);
        n += count;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn firmware_and_platform_windows_clear_private_pages() {
        for (start, end) in [
            (0x4000_0000, 0xf000_0000),
            (0xfec0_0000, 0xfec0_1000),
            (0xfee0_0000, 0xfee0_1000),
            (0xffc0_0000, 0x1_0000_0000),
        ] {
            assert!(!reserved(start, end));
        }
        assert!(!reserved(0, IDENTITY));
        assert!(reserved(IDENTITY, TSS));
        assert!(reserved(TSS + 2 * PAGE, TSS + 3 * PAGE));
        assert!(!reserved(TSS + 3 * PAGE, 1 << 32));
    }

    #[test]
    fn every_word_boundary() {
        for start in 0..64 {
            for pages in 1..=129 {
                let mut words = [u64::MAX; 3];
                let mut out = [u64::MAX; 4];
                super::extract(&mut words, start, pages, &mut out);
                for i in 0..192 {
                    assert_eq!(
                        words[i / 64] >> (i % 64) & 1,
                        u64::from(!(start..start + pages).contains(&i))
                    );
                    assert_eq!(out[i / 64] >> (i % 64) & 1, u64::from(i < pages));
                }
                assert_eq!(out[3], 0);
            }
        }
    }
}
