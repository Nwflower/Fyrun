//! Lazy ASID ways, each with separate EL0 and EL1 PAN banks. With `A1 = 0`, a
//! live ASID owns at most one way. With `A1 = 1`, ways are keyed by the full
//! `(asid, ttbr0, ttbr1)` tag so KPTI and `cpu_do_switch_mm` preserve warm banks.
use super::{Entry, FastTlb, Layout, Slot, asid, scan_bits};
use crate::abi::{IBTC_LEN, IBTC_WAYS, IbtcEntry, IbtcTable, ibtc_slot};
use crate::engine::IbtcContext;
use crate::ram::Ram;
use fyrun_arm64::{CpuState, Invalidate};

pub(crate) const ASID_WAYS: usize = 32;
const IBTC_WORDS: usize = IBTC_LEN / 64;
const BANK_COUNT: usize = 3;
const BANK_EL0: usize = 0;
const BANK_EL1_PAN0: usize = 1;
const BANK_EL1_PAN1: usize = 2;
const IBTC_BLOOM_WORDS: usize = 8;

#[inline]
fn page_key(va: u64, shift: u8) -> u64 {
    (va & 0x00ff_ffff_ffff_ffff) >> shift
}

#[inline]
fn bloom_bits(page: u64) -> (usize, usize) {
    let h1 = page.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let h2 = (h1 ^ (h1 >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    ((h1 >> 55) as usize, (h2 >> 55) as usize)
}

#[inline]
fn bank_index(el: u8, pan: bool) -> usize {
    match (el, pan) {
        (0, _) => BANK_EL0,
        (_, true) => BANK_EL1_PAN1,
        _ => BANK_EL1_PAN0,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BankTag {
    pub asid: u16,
    pub ttbr0: u64,
    pub ttbr1: u64,
}

#[inline]
fn tag_hint_index(tag: BankTag) -> usize {
    let h = usize::from(tag.asid) ^ ((tag.ttbr0 >> 12) as usize) ^ ((tag.ttbr1 >> 12) as usize);
    h & 63
}

#[inline]
fn bank_tag(cpu: &CpuState) -> Option<BankTag> {
    let sys = &cpu.sys;
    (sys.sctlr_el1 & 1 != 0).then(|| BankTag {
        asid: asid(cpu),
        ttbr0: sys.ttbr0_el1,
        ttbr1: sys.ttbr1_el1,
    })
}

#[inline]
fn normalize_ibtc_ctx(mut ctx: IbtcContext) -> IbtcContext {
    // Keep the persistent lock-free IBTC intact across transient guarded SMP windows.
    ctx.mode.lockfree_smp_store = true;
    ctx
}

/// Single privilege/PAN bank pairing a `FastTlb` with a sparse-bitmap `IBTC`.
struct TlbBank {
    tlb: FastTlb,
    ibtc: Box<IbtcTable>,
    ibtc_occupied: [u64; IBTC_WORDS],
    ibtc_lower_or_nonglobal: [u64; IBTC_WORDS],
    ibtc_global: [u64; IBTC_WORDS],
    ibtc_has_occupied: bool,
    ibtc_has_lower_or_nonglobal: bool,
    ibtc_has_global: bool,
    ibtc_has_block: [bool; 2],
    ibtc_page_bloom: [u64; IBTC_BLOOM_WORDS],
    ibtc_ctx: Option<IbtcContext>,
}

impl TlbBank {
    fn new(count: usize) -> Self {
        Self {
            tlb: FastTlb::new(count),
            ibtc: Box::new(IbtcTable {
                entries: [IbtcEntry::EMPTY; IBTC_LEN],
            }),
            ibtc_occupied: [0; IBTC_WORDS],
            ibtc_lower_or_nonglobal: [0; IBTC_WORDS],
            ibtc_global: [0; IBTC_WORDS],
            ibtc_has_occupied: false,
            ibtc_has_lower_or_nonglobal: false,
            ibtc_has_global: false,
            ibtc_has_block: [false; 2],
            ibtc_page_bloom: [0; IBTC_BLOOM_WORDS],
            ibtc_ctx: None,
        }
    }

    #[inline]
    fn bloom_insert(&mut self, page: u64) {
        let (b1, b2) = bloom_bits(page);
        self.ibtc_page_bloom[b1 >> 6] |= 1u64 << (b1 & 63);
        self.ibtc_page_bloom[b2 >> 6] |= 1u64 << (b2 & 63);
    }

    #[inline]
    fn bloom_may_contain(&self, page: u64) -> bool {
        let (b1, b2) = bloom_bits(page);
        self.ibtc_page_bloom[b1 >> 6] & (1u64 << (b1 & 63)) != 0
            && self.ibtc_page_bloom[b2 >> 6] & (1u64 << (b2 & 63)) != 0
    }

    // The active bank was bound to this entry's final RAM borrow. Require
    // the identical window and backing pointer before exposing native tags.
    fn matches(&self, active: &FastTlb, asid: u16, ctx: IbtcContext) -> bool {
        self.ibtc_ctx == Some(normalize_ibtc_ctx(ctx))
            && self.tlb.matches(active, asid, ctx.el, ctx.pan)
    }

    fn sync_context(&mut self, ctx: IbtcContext) {
        let norm = normalize_ibtc_ctx(ctx);
        if let Some(prev) = self.ibtc_ctx
            && prev != norm
        {
            self.clear_ibtc();
            if prev.smp != norm.smp || prev.mmu != norm.mmu || prev.layout != norm.layout {
                self.tlb.clear_fast();
            }
        }
        self.ibtc_ctx = Some(norm);
    }

    #[inline]
    fn ibtc_matches(&self, pc: u64, target: u64) -> bool {
        let s0 = ibtc_slot(pc);
        pc != IbtcEntry::EMPTY.pc
            && self.ibtc.entries[s0..s0 + IBTC_WAYS]
                .iter()
                .any(|e| e.pc == pc && e.target == target)
    }

    #[inline]
    fn move_ibtc_slot(&mut self, from: usize, to: usize) {
        self.ibtc.entries[to] = self.ibtc.entries[from];
        let copy_bit = |bits: &mut [u64; IBTC_WORDS]| {
            let value = (bits[from >> 6] >> (from & 63)) & 1;
            let word = &mut bits[to >> 6];
            *word = (*word & !(1 << (to & 63))) | (value << (to & 63));
        };
        copy_bit(&mut self.ibtc_occupied);
        copy_bit(&mut self.ibtc_lower_or_nonglobal);
        copy_bit(&mut self.ibtc_global);
    }

    #[inline]
    fn clear_ibtc_slot(&mut self, slot: usize) {
        self.ibtc.entries[slot] = IbtcEntry::EMPTY;
        let (w, bit) = (slot >> 6, 1u64 << (slot & 63));
        self.ibtc_occupied[w] &= !bit;
        self.ibtc_lower_or_nonglobal[w] &= !bit;
        self.ibtc_global[w] &= !bit;
    }

    fn clear_ibtc(&mut self) {
        if !self.ibtc_has_occupied {
            self.ibtc_has_global = false;
            self.ibtc_has_block = [false; 2];
            self.ibtc_page_bloom = [0; IBTC_BLOOM_WORDS];
            return;
        }
        for w in 0..IBTC_WORDS {
            let bits = std::mem::take(&mut self.ibtc_occupied[w]);
            if bits == 0 {
                continue;
            }
            self.ibtc_lower_or_nonglobal[w] = 0;
            self.ibtc_global[w] = 0;
            scan_bits(bits, w << 6, |slot, _| {
                self.ibtc.entries[slot] = IbtcEntry::EMPTY
            });
        }
        self.ibtc_has_occupied = false;
        self.ibtc_has_lower_or_nonglobal = false;
        self.ibtc_has_global = false;
        self.ibtc_has_block = [false; 2];
        self.ibtc_page_bloom = [0; IBTC_BLOOM_WORDS];
    }

    fn clear_all(&mut self) {
        self.tlb.clear_all_and_reset_ctx();
        self.clear_ibtc();
        self.ibtc_ctx = None;
    }

    fn install_ibtc(&mut self, pc: u64, target: u64, global: bool, is_block: bool) {
        if target == 0 || pc == IbtcEntry::EMPTY.pc {
            self.invalidate_ibtc_pc(pc);
            return;
        }
        let slot = ibtc_slot(pc);
        let (w, bit) = (slot >> 6, 1u64 << (slot & 63));
        // Both ways share a word. Only losing its last bit can empty a bitmap.
        let (prev_g, prev_ng) = (self.ibtc_global[w], self.ibtc_lower_or_nonglobal[w]);
        let old = self.ibtc.entries[slot].pc;
        // Refresh or install in Way 0. Moving an empty Way 0 on promotion
        // also clears the old copy in Way 1 after a targeted invalidation.
        if old != pc && (old != IbtcEntry::EMPTY.pc || self.ibtc.entries[slot + 1].pc == pc) {
            self.move_ibtc_slot(slot, slot + 1);
        }
        self.ibtc.entries[slot] = IbtcEntry { pc, target };
        self.ibtc_occupied[w] |= bit;
        self.ibtc_has_occupied = true;
        let upper = pc & (1 << 55) != 0;
        self.ibtc_has_block[usize::from(upper)] |= is_block;
        match self.ibtc_ctx {
            Some(ctx) => self.bloom_insert(page_key(pc, ctx.layout.shift(pc))),
            None => self.ibtc_page_bloom.fill(!0),
        }
        if global {
            self.ibtc_global[w] |= bit;
            self.ibtc_has_global = true;
        } else {
            self.ibtc_global[w] &= !bit;
            if prev_g != 0 && self.ibtc_global[w] == 0 {
                self.ibtc_has_global = self.ibtc_global.iter().any(|&bits| bits != 0);
            }
        }
        if !upper || !global {
            self.ibtc_lower_or_nonglobal[w] |= bit;
            self.ibtc_has_lower_or_nonglobal = true;
        } else {
            self.ibtc_lower_or_nonglobal[w] &= !bit;
            if prev_ng != 0 && self.ibtc_lower_or_nonglobal[w] == 0 {
                self.ibtc_has_lower_or_nonglobal =
                    self.ibtc_lower_or_nonglobal.iter().any(|&bits| bits != 0);
            }
        }
    }

    fn invalidate_ibtc_pc(&mut self, pc: u64) {
        if pc != IbtcEntry::EMPTY.pc {
            let s0 = ibtc_slot(pc);
            for slot in s0..s0 + IBTC_WAYS {
                if self.ibtc.entries[slot].pc == pc {
                    self.clear_ibtc_slot(slot);
                }
            }
        }
    }

    fn prune_ibtc(
        &mut self,
        select: impl Fn(&Self, usize) -> u64,
        mut drop_pc: impl FnMut(u64) -> bool,
    ) {
        let (mut any_occ, mut any_ng, mut any_g) = (false, false, false);
        for w in 0..IBTC_WORDS {
            let bits = select(self, w);
            scan_bits(bits, w << 6, |slot, _| {
                if drop_pc(self.ibtc.entries[slot].pc) {
                    self.clear_ibtc_slot(slot);
                }
            });
            any_occ |= self.ibtc_occupied[w] != 0;
            any_ng |= self.ibtc_lower_or_nonglobal[w] != 0;
            any_g |= self.ibtc_global[w] != 0;
        }
        self.ibtc_has_occupied = any_occ;
        self.ibtc_has_lower_or_nonglobal = any_ng;
        self.ibtc_has_global = any_g;
        if !any_occ {
            self.ibtc_has_block = [false; 2];
            self.ibtc_page_bloom = [0; IBTC_BLOOM_WORDS];
        }
    }

    fn invalidate_lower_and_nonglobal(&mut self, new_asid: u16, asid_changed: bool) {
        self.tlb
            .invalidate_lower_and_nonglobal(new_asid, asid_changed);
        if !self.ibtc_has_lower_or_nonglobal {
            self.ibtc_has_block[0] = false;
            return;
        }
        self.prune_ibtc(
            |s, w| s.ibtc_lower_or_nonglobal[w],
            |pc| asid_changed || (pc & (1 << 55) == 0),
        );
        self.ibtc_has_block[0] = false;
    }

    fn invalidate_nonglobal(&mut self) {
        self.tlb.invalidate_nonglobal();
        if self.ibtc_has_lower_or_nonglobal {
            self.prune_ibtc(
                |s, w| s.ibtc_lower_or_nonglobal[w] & !s.ibtc_global[w],
                |_| true,
            );
        }
    }

    #[inline]
    fn should_scan_ibtc(&self, va: u64, shift: u8, only_global: bool) -> bool {
        if !self.ibtc_has_occupied || (only_global && !self.ibtc_has_global) {
            return false;
        }
        let upper = va & (1 << 55) != 0;
        if !upper && !self.ibtc_has_lower_or_nonglobal {
            return false;
        }
        if self.ibtc_has_block[usize::from(upper)] {
            return true;
        }
        self.ibtc_ctx.is_none_or(|c| c.layout.shift(va) != shift)
            || self.bloom_may_contain(page_key(va, shift))
    }

    fn invalidate_va(&mut self, va: u64, shift: u8, only_global: bool) {
        self.tlb.invalidate_va(va, only_global);
        if !self.should_scan_ibtc(va, shift, only_global) {
            return;
        }
        let upper = va & (1 << 55) != 0;
        let half_has_block = self.ibtc_has_block[usize::from(upper)];
        let target_page = page_key(va, shift);
        let mask = |s: &Self, w| {
            let occ = s.ibtc_occupied[w];
            if only_global {
                occ & s.ibtc_global[w]
            } else {
                occ
            }
        };
        let hit = |pc: u64| {
            if half_has_block {
                (pc & (1 << 55) != 0) == upper
            } else {
                page_key(pc, shift) == target_page
            }
        };
        self.prune_ibtc(mask, hit);
        if half_has_block && !only_global {
            self.ibtc_has_block[usize::from(upper)] = false;
        }
    }
}

struct AsidBankSet {
    banks: [TlbBank; BANK_COUNT],
    tag: Option<BankTag>,
    lru_tick: u64,
}

impl AsidBankSet {
    fn new(count: usize) -> Self {
        Self {
            banks: std::array::from_fn(|_| TlbBank::new(count)),
            tag: None,
            lru_tick: 0,
        }
    }

    fn clear_all(&mut self) {
        self.banks.iter_mut().for_each(TlbBank::clear_all);
        (self.tag, self.lru_tick) = (None, 0);
    }

    /// Isolates `EL0` and lower-half (`TTBR0`) entries while preserving global `TTBR1`
    /// kernel entries in `EL1/PAN=0` and `EL1/PAN=1`.
    fn invalidate_lower(&mut self, new_asid: u16, asid_changed: bool) {
        self.banks[BANK_EL0].tlb.update_asid_after_clear(new_asid);
        self.banks[BANK_EL0].clear_ibtc();
        for idx in [BANK_EL1_PAN0, BANK_EL1_PAN1] {
            self.banks[idx].invalidate_lower_and_nonglobal(new_asid, asid_changed);
        }
    }

    fn matches_asid(&self, asid: u16) -> bool {
        match self.tag {
            Some(tag) => tag.asid == asid,
            None => self
                .banks
                .iter()
                .any(|b| b.tlb.context_asid().is_some_and(|a| a == asid)),
        }
    }
}

pub(crate) struct FastTlbBanks {
    sets: Vec<AsidBankSet>,
    tag_hint: [u8; 64],
    active_set: usize,
    active_bank: usize,
    lru_clock: u64,
    empty_entries: Vec<Entry>,
}

impl std::ops::Index<usize> for FastTlbBanks {
    type Output = Slot;
    fn index(&self, i: usize) -> &Slot {
        &self.active_bank().tlb[i]
    }
}

impl FastTlbBanks {
    pub fn new(count: usize) -> Self {
        Self {
            sets: vec![AsidBankSet::new(count)],
            tag_hint: [u8::MAX; 64],
            active_set: 0,
            active_bank: BANK_EL1_PAN0,
            lru_clock: 0,
            empty_entries: vec![Entry::default(); count],
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.empty_entries.len()
    }
    #[inline]
    fn active_bank(&self) -> &TlbBank {
        &self.sets[self.active_set].banks[self.active_bank]
    }
    #[inline]
    fn active_bank_mut(&mut self) -> &mut TlbBank {
        &mut self.sets[self.active_set].banks[self.active_bank]
    }
    fn for_each_bank(&mut self, mut f: impl FnMut(&mut TlbBank)) {
        for set in &mut self.sets {
            for bank in &mut set.banks {
                f(bank);
            }
        }
    }
    #[inline]
    fn find_tag(&self, tag: BankTag) -> Option<usize> {
        let i = usize::from(self.tag_hint[tag_hint_index(tag)]);
        if self.sets.get(i).is_some_and(|s| s.tag == Some(tag)) {
            Some(i)
        } else {
            self.sets.iter().position(|s| s.tag == Some(tag))
        }
    }
    fn retag(&mut self, i: usize, tag: Option<BankTag>) {
        if let Some(old) = self.sets[i].tag {
            let hint = &mut self.tag_hint[tag_hint_index(old)];
            if *hint == i as u8 {
                *hint = u8::MAX;
            }
        }
        self.sets[i].tag = tag;
        if let Some(t) = tag {
            self.tag_hint[tag_hint_index(t)] = i as u8;
        }
    }
    #[inline]
    fn touch_set(&mut self, idx: usize) {
        self.lru_clock = self.lru_clock.wrapping_add(1);
        self.sets[idx].lru_tick = self.lru_clock;
    }
    #[inline]
    pub fn select(&mut self, cpu: &CpuState) {
        self.active_bank = bank_index(cpu.pstate.el, cpu.pan);
        if let Some(tag) = bank_tag(cpu) {
            if self.sets[self.active_set].tag.is_none() {
                self.retag(self.active_set, Some(tag));
                self.touch_set(self.active_set);
            }
        } else {
            self.active_set = 0;
        }
    }
    #[inline]
    pub fn active_tlb(&self) -> &FastTlb {
        &self.active_bank().tlb
    }
    #[inline]
    pub fn active_tlb_mut(&mut self) -> &mut FastTlb {
        &mut self.active_bank_mut().tlb
    }
    #[inline]
    pub fn data_tlb_mut(&mut self, unprivileged: bool) -> &mut FastTlb {
        if unprivileged {
            self.el0_tlb_mut()
        } else {
            self.active_tlb_mut()
        }
    }
    #[inline]
    pub fn active_ibtc(&self) -> &[IbtcEntry; IBTC_LEN] {
        &self.active_bank().ibtc.entries
    }
    #[inline]
    pub fn active_ibtc_matches(&self, pc: u64, target: u64) -> bool {
        self.active_bank().ibtc_matches(pc, target)
    }
    pub fn bind(
        &mut self,
        cpu: &CpuState,
        smp: bool,
        ram: &mut Ram<'_>,
        stats: &mut crate::JitStats,
    ) {
        self.select(cpu);
        self.active_tlb_mut().bind(cpu, smp, ram, stats);
        if self.active_bank != BANK_EL0 {
            self.el0_tlb_mut().bind_for(cpu, smp, ram, stats, 0, false);
        }
    }
    pub fn sync_active_ibtc_ctx(&mut self, ctx: IbtcContext) {
        self.active_bank_mut().sync_context(ctx);
    }
    pub fn cached(&self, tag: BankTag, mut ctx: IbtcContext) -> Option<(usize, usize)> {
        let i = self.find_tag(tag)?;
        if self.sets[i].tag != Some(tag) {
            return None;
        }
        // SVC/ERET resolve before CPU commit. Use the destination UAO for code matching.
        ctx.mode.uao = ctx.uao;
        let b = bank_index(ctx.el, ctx.pan);
        self.sets[i].banks[b]
            .matches(self.active_tlb(), tag.asid, ctx)
            .then_some((i, b))
    }
    pub fn activate(&mut self, (set, bank): (usize, usize)) {
        if self.active_set != set {
            self.active_set = set;
            self.touch_set(set);
        }
        self.active_bank = bank;
    }
    pub fn install_ibtc(
        &mut self,
        ctx: IbtcContext,
        pc: u64,
        target: u64,
        global: bool,
        is_block: bool,
    ) {
        self.sync_active_ibtc_ctx(ctx);
        self.active_bank_mut()
            .install_ibtc(pc, target, global, is_block);
    }
    pub fn invalidate_ibtc_pc(&mut self, pc: u64) {
        self.active_bank_mut().invalidate_ibtc_pc(pc);
    }
    pub fn clear_all_ibtc(&mut self) {
        self.for_each_bank(TlbBank::clear_ibtc);
    }
    pub fn clear_all_ibtc_ctx(&mut self) {
        self.for_each_bank(|bank| bank.ibtc_ctx = None);
    }
    pub fn clear_all(&mut self) {
        self.sets.iter_mut().for_each(AsidBankSet::clear_all);
        self.tag_hint.fill(u8::MAX);
        (self.active_set, self.lru_clock) = (0, 0);
    }
    /// Evicts `page` across every cached ASID way and privilege/PAN bank so publishing a
    /// compiled code page strips writable and IC-clean tags even in inactive cached ASIDs.
    pub fn evict_physical_page_all(&mut self, page: u64) {
        self.for_each_bank(|bank| {
            bank.tlb
                .evict_physical_page(page, super::READ | super::WRITE)
        });
    }

    pub fn evict_ic_clean_page_all(&mut self, page: u64) {
        self.for_each_bank(|bank| bank.tlb.evict_physical_page(page, super::IC_CLEAN));
    }

    fn switch_to_tag(&mut self, tag: BankTag, reuse_asid: bool) {
        let idx = self
            .find_tag(tag)
            .or_else(|| {
                reuse_asid
                    .then(|| {
                        self.sets
                            .iter()
                            .position(|s| s.tag.is_some_and(|t| t.asid == tag.asid))
                    })
                    .flatten()
            })
            .unwrap_or_else(|| self.allocate_way());
        if self.sets[idx].tag != Some(tag) {
            match self.sets[idx].tag {
                Some(old) if old.ttbr1 == tag.ttbr1 => {
                    self.sets[idx].invalidate_lower(tag.asid, old.asid != tag.asid);
                }
                Some(_) => {
                    self.retag(idx, None);
                    self.sets[idx].clear_all();
                }
                None => {}
            }
            self.retag(idx, Some(tag));
        }
        self.active_set = idx;
        self.touch_set(idx);
    }

    /// Handles `MSR TTBR0_EL1`: O(1) switch on `BankTag` hit. With `A1 = 0`, reuses a
    /// live way sharing the same ASID; with `A1 = 1`, allows multiple ways per ASID so
    /// Linux `cpu_do_switch_mm` (`reserved_pg_dir`) never evicts user `pgd` ways.
    pub fn on_ttbr0_write(&mut self, cpu: &CpuState, old_ttbr0: u64) {
        let new_ttbr0 = cpu.sys.ttbr0_el1;
        if new_ttbr0 == old_ttbr0 {
            return;
        }
        let Some(tag) = bank_tag(cpu) else {
            self.active_set = 0;
            self.retag(0, None);
            self.sets[0].invalidate_lower(asid(cpu), false);
            return;
        };
        let a1 = cpu.sys.tcr_el1 & (1 << 22) != 0;
        if self.sets[self.active_set].tag.is_none() {
            let old_asid = if a1 {
                tag.asid
            } else {
                cpu.sys.asid(old_ttbr0)
            };
            self.retag(
                self.active_set,
                Some(BankTag {
                    asid: old_asid,
                    ttbr0: old_ttbr0,
                    ttbr1: tag.ttbr1,
                }),
            );
            self.touch_set(self.active_set);
        }
        self.switch_to_tag(tag, !a1);
    }

    /// Handles `MSR TTBR1_EL1`: no-op if unchanged; with `A1 = 1`, O(1) switch on
    /// `BankTag` hit (preserving KPTI and `cpu_do_switch_mm` ways); with `A1 = 0`,
    /// clears all ways (returning `true`) so upper-half translations never go stale.
    pub fn on_ttbr1_write(&mut self, cpu: &CpuState, old_ttbr1: u64) -> bool {
        let new_ttbr1 = cpu.sys.ttbr1_el1;
        if new_ttbr1 == old_ttbr1 {
            return false;
        }
        let Some(tag) = bank_tag(cpu) else {
            self.active_set = 0;
            self.retag(0, None);
            return false;
        };
        if cpu.sys.tcr_el1 & (1 << 22) == 0 {
            self.clear_all();
            return true;
        }
        if self.sets[self.active_set].tag.is_none() {
            self.retag(
                self.active_set,
                Some(BankTag {
                    asid: cpu.sys.asid(old_ttbr1),
                    ttbr0: tag.ttbr0,
                    ttbr1: old_ttbr1,
                }),
            );
            self.touch_set(self.active_set);
        }
        self.switch_to_tag(tag, false);
        false
    }

    fn allocate_way(&mut self) -> usize {
        if let Some(i) = self.sets.iter().position(|s| s.tag.is_none()) {
            return i;
        }
        if self.sets.len() < ASID_WAYS {
            self.sets.push(AsidBankSet::new(self.len()));
            return self.sets.len() - 1;
        }
        (0..self.sets.len())
            .min_by_key(|&i| self.sets[i].lru_tick)
            .unwrap_or(0)
    }

    /// Targeted invalidation for `Invalidate::{Asid, Va, AllAsidsVa}`.
    /// Caller handles `Invalidate::All` via `clear_fast()`.
    pub fn invalidate_targeted(&mut self, kind: Invalidate, operand: u64, cpu: &CpuState) {
        let layout = Layout::new(cpu, self.len());
        match kind {
            Invalidate::All => self.clear_all(),
            Invalidate::Asid => {
                let target_asid = cpu.sys.asid(operand);
                for set in &mut self.sets {
                    if set.matches_asid(target_asid) {
                        set.banks.iter_mut().for_each(TlbBank::invalidate_nonglobal);
                    }
                }
            }
            Invalidate::Va | Invalidate::AllAsidsVa => {
                let target = (kind == Invalidate::Va).then(|| cpu.sys.asid(operand));
                let va = (operand << 12) & 0x00ff_ffff_ffff_ffff;
                let shift = layout.shift(va);
                for set in &mut self.sets {
                    let only_global = target.is_some_and(|a| !set.matches_asid(a));
                    for bank in &mut set.banks {
                        bank.invalidate_va(va, shift, only_global);
                    }
                }
            }
        }
    }
    pub fn prepare_profile(&mut self, layout: Layout, va: u64) {
        self.active_tlb_mut().prepare_profile(layout, va);
    }
    pub fn el0_tlb(&self) -> &FastTlb {
        &self.sets[self.active_set].banks[BANK_EL0].tlb
    }
    pub fn el0_tlb_mut(&mut self) -> &mut FastTlb {
        &mut self.sets[self.active_set].banks[BANK_EL0].tlb
    }
    pub fn el0_entries_ptr(&self) -> *const Entry {
        let el0 = self.el0_tlb();
        if self.active_bank == BANK_EL0 || el0.same_domain_for(self.active_tlb(), 0, false) {
            el0.entries.as_ptr()
        } else {
            self.empty_entries.as_ptr()
        }
    }
    #[inline]
    pub fn invalidate_if_pa_conflict(&mut self, layout: Layout, pc: u64, pa: u64) {
        let tlb = self.active_tlb_mut();
        if tlb.conflicts_pa(layout, pc, pa) {
            tlb.invalidate(layout.index(pc));
        }
    }
}

#[cfg(test)]
#[path = "asid_banks_tests.rs"]
mod tests;
