/// FEAT_TLBIRANGE interval [start, end) in the untagged 56-bit VA space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TlbiRange {
    pub start: u64,
    pub end: u64,
    pub tg_shift: u8,
    pub pages: u64,
    pub upper: bool,
}

impl TlbiRange {
    /// Reserved TG or a range leaving its TTBR half requires a full flush.
    pub fn decode(operand: u64) -> Option<Self> {
        let tg_shift = match (operand >> 46) & 3 {
            1 => 12,
            2 => 14,
            3 => 16,
            _ => return None,
        };
        let scale = ((operand >> 44) & 3) as u32;
        let num = (operand >> 39) & 31;
        let pages = (num + 1) << (5 * scale + 1);
        // DS is unsupported. BaseADDR is a signed 37-bit granule number.
        // Ignore TTL[38:37] so overlapping translations at all levels are removed.
        let start = (super::sign(operand, 37) << tg_shift) & 0x00ff_ffff_ffff_ffff;
        Self::checked(start, tg_shift, pages)
    }

    fn checked(start: u64, tg_shift: u8, pages: u64) -> Option<Self> {
        let end = u128::from(start) + (u128::from(pages) << tg_shift);
        let upper = start >= 1 << 55;
        let half_limit = if upper { 1u128 << 56 } else { 1u128 << 55 };
        if end > half_limit {
            return None;
        }
        Some(Self {
            start,
            end: end as u64,
            tg_shift,
            pages,
            upper,
        })
    }

    pub const fn overlaps(self, entry_start: u64, entry_size: u64) -> bool {
        entry_start < self.end && self.start < entry_start.saturating_add(entry_size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn granules_counts_and_signed_bases() {
        for (tg, shift, base) in [
            (1u64, 12u8, 0xffff_8000_0000_1000u64),
            (2, 14, 0xffff_fe00_0700_4000),
            (3, 16, 0xffff_8000_0001_0000),
        ] {
            for va in [base, 0x1234_0000] {
                for (scale, unit) in [2u64, 64, 2048, 65536].into_iter().enumerate() {
                    for num in 0..32u64 {
                        let operand = (0xabcd << 48)
                            | (tg << 46)
                            | ((scale as u64) << 44)
                            | (num << 39)
                            | (3 << 37)
                            | ((va >> shift) & crate::ones(37));
                        let range = TlbiRange::decode(operand).unwrap();
                        let start = va & 0x00ff_ffff_ffff_ffff;
                        let pages = unit * (num + 1);
                        assert_eq!(
                            (range.tg_shift, range.pages, range.upper),
                            (shift, pages, va == base)
                        );
                        assert_eq!((range.start, range.end), (start, start + (pages << shift)));
                    }
                }
            }
        }
    }

    #[test]
    fn boundaries_and_fallback() {
        assert!(TlbiRange::decode(0).is_none());
        let last = (1 << 46) | crate::ones(37);
        assert!(TlbiRange::decode(last).is_none());
        let range = TlbiRange::decode(last - 1).unwrap();
        assert_eq!(range.end, 1 << 56);
        assert!(!range.overlaps(range.start - 4096, 4096));
        assert!(range.overlaps(range.start - 4096, 8192));
        assert!(!range.overlaps(range.end, 4096));
        // Signed BaseADDR cannot reach the lower half's limit on today's granules.
        assert!(TlbiRange::checked((1 << 55) - 4096, 12, 2).is_none());
        assert!(TlbiRange::checked((1 << 55) - 8192, 12, 2).is_some());
    }
}
