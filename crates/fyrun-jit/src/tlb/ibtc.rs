//! Two-way branch targets and sparse invalidation metadata shared by both store modes.
use super::scan_bits;
use crate::abi::{IBTC_LEN, IBTC_WAYS, IbtcEntry, IbtcTable, ibtc_slot};
use crate::engine::IbtcContext;

const IBTC_WORDS: usize = IBTC_LEN / 64;
const IBTC_BLOOM_WORDS: usize = 8;

#[inline]
pub(super) fn page_key(va: u64, shift: u8) -> u64 {
    (va & 0x00ff_ffff_ffff_ffff) >> shift
}

#[inline]
fn bloom_bits(page: u64) -> (usize, usize) {
    let h1 = page.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let h2 = (h1 ^ (h1 >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    ((h1 >> 55) as usize, (h2 >> 55) as usize)
}

pub(super) struct IbtcState {
    pub(super) table: Box<IbtcTable>,
    occupied: [u64; IBTC_WORDS],
    lower_or_nonglobal: [u64; IBTC_WORDS],
    global: [u64; IBTC_WORDS],
    has_occupied: bool,
    has_lower_or_nonglobal: bool,
    has_global: bool,
    pub(super) has_block: [bool; 2],
    page_bloom: [u64; IBTC_BLOOM_WORDS],
    pub(super) ctx: Option<IbtcContext>,
}

impl IbtcState {
    pub(super) fn new() -> Self {
        Self {
            table: Box::new(IbtcTable {
                entries: [IbtcEntry::EMPTY; IBTC_LEN],
            }),
            occupied: [0; IBTC_WORDS],
            lower_or_nonglobal: [0; IBTC_WORDS],
            global: [0; IBTC_WORDS],
            has_occupied: false,
            has_lower_or_nonglobal: false,
            has_global: false,
            has_block: [false; 2],
            page_bloom: [0; IBTC_BLOOM_WORDS],
            ctx: None,
        }
    }

    #[inline]
    fn bloom_insert(&mut self, page: u64) {
        let (b1, b2) = bloom_bits(page);
        self.page_bloom[b1 >> 6] |= 1u64 << (b1 & 63);
        self.page_bloom[b2 >> 6] |= 1u64 << (b2 & 63);
    }

    #[inline]
    fn bloom_may_contain(&self, page: u64) -> bool {
        let (b1, b2) = bloom_bits(page);
        self.page_bloom[b1 >> 6] & (1u64 << (b1 & 63)) != 0
            && self.page_bloom[b2 >> 6] & (1u64 << (b2 & 63)) != 0
    }

    #[inline]
    pub(super) fn matches(&self, pc: u64, target: u64) -> bool {
        let s0 = ibtc_slot(pc);
        pc != IbtcEntry::EMPTY.pc
            && self.table.entries[s0..s0 + IBTC_WAYS]
                .iter()
                .any(|e| e.pc == pc && e.target == target)
    }

    #[inline]
    fn move_slot(&mut self, from: usize, to: usize) {
        self.table.entries[to] = self.table.entries[from];
        let copy_bit = |bits: &mut [u64; IBTC_WORDS]| {
            let value = (bits[from >> 6] >> (from & 63)) & 1;
            let word = &mut bits[to >> 6];
            *word = (*word & !(1 << (to & 63))) | (value << (to & 63));
        };
        copy_bit(&mut self.occupied);
        copy_bit(&mut self.lower_or_nonglobal);
        copy_bit(&mut self.global);
    }

    #[inline]
    fn clear_slot(&mut self, slot: usize) {
        self.table.entries[slot] = IbtcEntry::EMPTY;
        let (w, bit) = (slot >> 6, 1u64 << (slot & 63));
        self.occupied[w] &= !bit;
        self.lower_or_nonglobal[w] &= !bit;
        self.global[w] &= !bit;
    }

    pub(super) fn clear(&mut self) {
        if !self.has_occupied {
            self.has_global = false;
            self.has_block = [false; 2];
            self.page_bloom = [0; IBTC_BLOOM_WORDS];
            return;
        }
        for w in 0..IBTC_WORDS {
            let bits = std::mem::take(&mut self.occupied[w]);
            if bits == 0 {
                continue;
            }
            self.lower_or_nonglobal[w] = 0;
            self.global[w] = 0;
            scan_bits(bits, w << 6, |slot, _| {
                self.table.entries[slot] = IbtcEntry::EMPTY
            });
        }
        self.has_occupied = false;
        self.has_lower_or_nonglobal = false;
        self.has_global = false;
        self.has_block = [false; 2];
        self.page_bloom = [0; IBTC_BLOOM_WORDS];
    }

    pub(super) fn install(&mut self, pc: u64, target: u64, global: bool, is_block: bool) {
        if target == 0 || pc == IbtcEntry::EMPTY.pc {
            self.invalidate_pc(pc);
            return;
        }
        let slot = ibtc_slot(pc);
        let (w, bit) = (slot >> 6, 1u64 << (slot & 63));
        // Both ways share a word. Only losing its last bit can empty a bitmap.
        let (prev_g, prev_ng) = (self.global[w], self.lower_or_nonglobal[w]);
        let old = self.table.entries[slot].pc;
        // Refresh or install in Way 0. Moving an empty Way 0 on promotion
        // also clears the old copy in Way 1 after a targeted invalidation.
        if old != pc && (old != IbtcEntry::EMPTY.pc || self.table.entries[slot + 1].pc == pc) {
            self.move_slot(slot, slot + 1);
        }
        self.table.entries[slot] = IbtcEntry { pc, target };
        self.occupied[w] |= bit;
        self.has_occupied = true;
        let upper = pc & (1 << 55) != 0;
        self.has_block[usize::from(upper)] |= is_block;
        match self.ctx {
            Some(ctx) => self.bloom_insert(page_key(pc, ctx.layout.shift(pc))),
            None => self.page_bloom.fill(!0),
        }
        if global {
            self.global[w] |= bit;
            self.has_global = true;
        } else {
            self.global[w] &= !bit;
            if prev_g != 0 && self.global[w] == 0 {
                self.has_global = self.global.iter().any(|&bits| bits != 0);
            }
        }
        if !upper || !global {
            self.lower_or_nonglobal[w] |= bit;
            self.has_lower_or_nonglobal = true;
        } else {
            self.lower_or_nonglobal[w] &= !bit;
            if prev_ng != 0 && self.lower_or_nonglobal[w] == 0 {
                self.has_lower_or_nonglobal = self.lower_or_nonglobal.iter().any(|&bits| bits != 0);
            }
        }
    }

    pub(super) fn invalidate_pc(&mut self, pc: u64) {
        if pc != IbtcEntry::EMPTY.pc {
            let s0 = ibtc_slot(pc);
            for slot in s0..s0 + IBTC_WAYS {
                if self.table.entries[slot].pc == pc {
                    self.clear_slot(slot);
                }
            }
        }
    }

    fn prune(
        &mut self,
        select: impl Fn(&Self, usize) -> u64,
        mut drop_pc: impl FnMut(u64) -> bool,
    ) {
        let (mut any_occ, mut any_ng, mut any_g) = (false, false, false);
        for w in 0..IBTC_WORDS {
            let bits = select(self, w);
            scan_bits(bits, w << 6, |slot, _| {
                if drop_pc(self.table.entries[slot].pc) {
                    self.clear_slot(slot);
                }
            });
            any_occ |= self.occupied[w] != 0;
            any_ng |= self.lower_or_nonglobal[w] != 0;
            any_g |= self.global[w] != 0;
        }
        self.has_occupied = any_occ;
        self.has_lower_or_nonglobal = any_ng;
        self.has_global = any_g;
        if !any_occ {
            self.has_block = [false; 2];
            self.page_bloom = [0; IBTC_BLOOM_WORDS];
        }
    }

    pub(super) fn invalidate_lower_and_nonglobal(&mut self, asid_changed: bool) {
        if !self.has_lower_or_nonglobal {
            self.has_block[0] = false;
            return;
        }
        self.prune(
            |s, w| s.lower_or_nonglobal[w],
            |pc| asid_changed || (pc & (1 << 55) == 0),
        );
        self.has_block[0] = false;
    }

    pub(super) fn invalidate_nonglobal(&mut self) {
        if self.has_lower_or_nonglobal {
            self.prune(|s, w| s.lower_or_nonglobal[w] & !s.global[w], |_| true);
        }
    }

    #[cfg(test)]
    #[inline]
    pub(super) fn should_scan(&self, va: u64, shift: u8, only_global: bool) -> bool {
        self.should_scan_pages(va, shift, 1, only_global)
    }

    #[inline]
    pub(super) fn should_scan_pages(
        &self,
        va: u64,
        shift: u8,
        pages: u64,
        only_global: bool,
    ) -> bool {
        if !self.has_occupied || (only_global && !self.has_global) {
            return false;
        }
        let upper = va & (1 << 55) != 0;
        if !upper && !self.has_lower_or_nonglobal {
            return false;
        }
        if self.has_block[usize::from(upper)] {
            return true;
        }
        self.ctx.is_none_or(|c| c.layout.shift(va) != shift)
            || pages > 16
            || (0..pages).any(|p| self.bloom_may_contain(page_key(va, shift) + p))
    }

    pub(super) fn invalidate_va(&mut self, va: u64, shift: u8, only_global: bool) {
        self.invalidate_pages(va, shift, 1, only_global);
    }

    pub(super) fn invalidate_pages(&mut self, va: u64, shift: u8, pages: u64, only_global: bool) {
        if !self.should_scan_pages(va, shift, pages, only_global) {
            return;
        }
        let upper = va & (1 << 55) != 0;
        let half_has_block = self.has_block[usize::from(upper)];
        let target_page = page_key(va, shift);
        let mask = |s: &Self, w| {
            let occ = s.occupied[w];
            if only_global { occ & s.global[w] } else { occ }
        };
        let hit = |pc: u64| {
            if half_has_block {
                (pc & (1 << 55) != 0) == upper
            } else {
                (target_page..target_page + pages).contains(&page_key(pc, shift))
            }
        };
        self.prune(mask, hit);
        if half_has_block && !only_global {
            self.has_block[usize::from(upper)] = false;
        }
    }
}

#[cfg(test)]
#[path = "ibtc_tests.rs"]
mod tests;
