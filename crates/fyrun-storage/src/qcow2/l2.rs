//! L2 geometry, allocation state and physical refcount coverage.
use super::header::{COPIED, Header, OFFSET, ZERO, invalid, zeros};
use crate::{VmmError, inflate};

pub(super) const COMPRESSED: u64 = 1 << 62;

#[derive(Clone, Copy, Default)]
pub(super) struct Entry {
    pub word: u64,
    pub bitmap: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Hole,
    Zero,
    Data,
}

impl Header {
    pub fn extended(&self) -> bool {
        self.features & 16 != 0
    }

    pub fn stride(&self) -> usize {
        if self.extended() { 2 } else { 1 }
    }

    pub fn entries(&self) -> u64 {
        self.cluster / (8 * self.stride() as u64)
    }

    pub fn unit(&self) -> u64 {
        if self.extended() {
            self.cluster / 32
        } else {
            self.cluster
        }
    }
}

impl Entry {
    pub fn from_words(words: &[u64]) -> Self {
        Self {
            word: words[0],
            bitmap: words.get(1).copied().unwrap_or(0),
        }
    }

    pub fn compressed(self) -> bool {
        self.word & COMPRESSED != 0
    }

    pub fn host(self) -> u64 {
        if self.compressed() {
            0
        } else {
            self.word & OFFSET
        }
    }

    // The low bits are a byte offset; the size counts additional sectors
    // from the sector containing the first byte, not from the first byte.
    fn compressed_range(self, c: u64) -> std::ops::Range<u64> {
        let shift = 70 - c.trailing_zeros();
        let start = self.word & ((1 << shift) - 1);
        let sectors = 1 + ((self.word & (COMPRESSED - 1)) >> shift);
        start..(start / 512 + sectors) * 512
    }

    pub fn hosts(self, c: u64) -> impl Iterator<Item = u64> {
        let host = self.host();
        let range = if self.compressed() {
            let r = self.compressed_range(c);
            r.start / c * c..r.end
        } else if host == 0 {
            0..0
        } else {
            host..host + c
        };
        range.step_by(c as usize)
    }

    pub fn validate(self, h: &Header, len: u64) -> Result<(), VmmError> {
        if self.compressed() {
            let r = self.compressed_range(h.cluster);
            if self.word & COPIED != 0
                || self.bitmap != 0
                || r.start < h.cluster
                || r.start >= 1 << 56
                || r.start >= len
                || r.end > len.div_ceil(512) * 512
                || r.end - r.start > h.cluster + 511
            {
                return Err(invalid("invalid compressed descriptor"));
            }
        } else {
            let host = h.descriptor(self.word, true, len)?;
            let data = self.bitmap as u32;
            if (host == 0 && data != 0) || data & (self.bitmap >> 32) as u32 != 0 {
                return Err(invalid("invalid subcluster bitmap"));
            }
        }
        Ok(())
    }

    pub fn kind(self, h: &Header, offset: u64) -> Kind {
        if self.compressed() {
            return Kind::Data;
        }
        if h.extended() {
            let bit = 1 << ((offset % h.cluster) / h.unit());
            if self.bitmap & bit != 0 {
                Kind::Data
            } else if self.bitmap & (bit << 32) != 0 {
                Kind::Zero
            } else {
                Kind::Hole
            }
        } else if self.word & ZERO != 0 {
            Kind::Zero
        } else if self.host() == 0 {
            Kind::Hole
        } else {
            Kind::Data
        }
    }

    pub fn run(self, h: &Header, at: u64) -> u64 {
        let pos = at % h.cluster;
        let mut end = (pos / h.unit() + 1) * h.unit();
        while end < h.cluster && self.kind(h, end) == self.kind(h, pos) {
            end += h.unit();
        }
        end - pos
    }

    pub fn inflate(
        self,
        c: u64,
        len: u64,
        read: impl FnOnce(u64, &mut [u8]) -> Result<(), VmmError>,
    ) -> Result<Vec<u8>, VmmError> {
        let r = self.compressed_range(c);
        let mut buf = zeros((r.end.min(len) - r.start) as usize)?;
        read(r.start, &mut buf)?;
        let mut out = zeros(c as usize)?;
        inflate::cluster(&buf, &mut out)?;
        Ok(out)
    }
}
