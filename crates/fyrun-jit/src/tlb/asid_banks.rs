//! Lazy ASID ways, each with separate EL0 and EL1 PAN banks. With `A1 = 0`, a
//! live ASID owns at most one way. With `A1 = 1`, ways are keyed by the full
//! `(asid, ttbr0, ttbr1)` tag so KPTI and `cpu_do_switch_mm` preserve warm banks.
use super::ibtc::IbtcState;
pub(super) use super::ibtc::page_key;
use super::{Entry, FAST_WAYS, FastTlb, Layout, Slot, TlbSet, asid};
use crate::abi::{IBTC_LEN, IbtcEntry};
use crate::engine::IbtcContext;
use crate::ram::Ram;
use fyrun_arm64::{CpuState, Invalidate, TlbiRange};

#[cfg(test)]
mod range_tests;

pub(crate) const ASID_WAYS: usize = 32;
const BANK_COUNT: usize = 3;
const BANK_EL0: usize = 0;
const BANK_EL1_PAN0: usize = 1;
const BANK_EL1_PAN1: usize = 2;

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
    ibtc: IbtcState,
}

impl TlbBank {
    fn new(count: usize) -> Self {
        Self {
            tlb: FastTlb::new(count),
            ibtc: IbtcState::new(),
        }
    }

    // The active bank was bound to this entry's final RAM borrow. Require
    // the identical window and backing pointer before exposing native tags.
    fn matches(&self, active: &FastTlb, asid: u16, ctx: IbtcContext) -> bool {
        self.ibtc.ctx == Some(normalize_ibtc_ctx(ctx))
            && self.tlb.matches(active, asid, ctx.el, ctx.pan)
    }

    fn sync_context(&mut self, ctx: IbtcContext) {
        let norm = normalize_ibtc_ctx(ctx);
        if let Some(prev) = self.ibtc.ctx
            && prev != norm
        {
            self.ibtc.clear();
            // SP and data alignment checks live in the generated code.
            if prev.smp != norm.smp
                || prev.mmu != norm.mmu
                || prev.layout.mask != norm.layout.mask
                || prev.layout.lower != norm.layout.lower
                || prev.layout.upper != norm.layout.upper
            {
                self.tlb.clear_fast();
            }
        }
        self.ibtc.ctx = Some(norm);
    }

    fn clear_all(&mut self) {
        self.tlb.clear_all_and_reset_ctx();
        self.ibtc.clear();
        self.ibtc.ctx = None;
    }

    fn invalidate_lower_and_nonglobal(&mut self, new_asid: u16, asid_changed: bool) {
        self.tlb
            .invalidate_lower_and_nonglobal(new_asid, asid_changed);
        self.ibtc.invalidate_lower_and_nonglobal(asid_changed);
    }

    fn invalidate_nonglobal(&mut self) {
        self.tlb.invalidate_nonglobal();
        self.ibtc.invalidate_nonglobal();
    }

    fn invalidate_va(&mut self, va: u64, shift: u8, only_global: bool) {
        self.tlb.invalidate_va(va, only_global);
        self.ibtc.invalidate_va(va, shift, only_global);
    }

    fn invalidate_va_range(&mut self, range: TlbiRange, only_global: bool) {
        self.tlb.invalidate_va_range(range, only_global);
        self.ibtc
            .invalidate_pages(range.start, range.tg_shift, range.pages, only_global);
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
        self.banks[BANK_EL0].ibtc.clear();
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
    // One transient table per vCPU, independent of the number of resident ASIDs.
    guarded_ibtc: IbtcState,
    guarded_key: Option<(usize, usize, Option<BankTag>, IbtcContext)>,
    lru_clock: u64,
    empty_sets: Vec<TlbSet>,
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
            guarded_ibtc: IbtcState::new(),
            guarded_key: None,
            lru_clock: 0,
            empty_sets: vec![TlbSet::default(); count / FAST_WAYS],
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.empty_sets.len() * FAST_WAYS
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
                self.clear_guarded_ibtc();
                self.retag(self.active_set, Some(tag));
                self.touch_set(self.active_set);
            }
        } else if self.active_set != 0 {
            self.clear_guarded_ibtc();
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
        &self.active_bank().ibtc.table.entries
    }
    #[inline]
    pub fn active_ibtc_matches(&self, pc: u64, target: u64) -> bool {
        self.active_bank().ibtc.matches(pc, target)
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
        debug_assert!(!ctx.smp || ctx.mode.lockfree_smp_store);
        self.active_bank_mut().sync_context(ctx);
    }
    pub fn guarded_ibtc(&self) -> &[IbtcEntry; IBTC_LEN] {
        &self.guarded_ibtc.table.entries
    }
    pub fn guarded_ibtc_matches(&self, pc: u64, target: u64) -> bool {
        self.guarded_ibtc.matches(pc, target)
    }
    fn clear_guarded_ibtc(&mut self) {
        if self.guarded_key.take().is_some() {
            self.guarded_ibtc.clear();
            self.guarded_ibtc.ctx = None;
        }
    }
    pub fn sync_guarded_ibtc(&mut self, ctx: IbtcContext) {
        debug_assert!(ctx.smp && !ctx.mode.lockfree_smp_store);
        // Never normalize this context. Only the exact guarded ABI can use these targets.
        let key = (
            self.active_set,
            self.active_bank,
            self.sets[self.active_set].tag,
            ctx,
        );
        if self.guarded_key != Some(key) {
            self.clear_guarded_ibtc();
            self.guarded_ibtc.ctx = Some(ctx);
            self.guarded_key = Some(key);
        }
    }
    pub fn install_guarded_ibtc(
        &mut self,
        ctx: IbtcContext,
        pc: u64,
        target: u64,
        global: bool,
        is_block: bool,
    ) {
        self.sync_guarded_ibtc(ctx);
        self.guarded_ibtc.install(pc, target, global, is_block);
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
            self.clear_guarded_ibtc();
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
            .ibtc
            .install(pc, target, global, is_block);
    }
    pub fn invalidate_ibtc_pc(&mut self, pc: u64) {
        self.active_bank_mut().ibtc.invalidate_pc(pc);
        self.guarded_ibtc.invalidate_pc(pc);
    }
    pub fn clear_all_ibtc(&mut self) {
        self.clear_guarded_ibtc();
        self.for_each_bank(|bank| bank.ibtc.clear());
    }
    pub fn clear_all_ibtc_ctx(&mut self) {
        self.clear_guarded_ibtc();
        self.for_each_bank(|bank| bank.ibtc.ctx = None);
    }
    pub fn clear_all(&mut self) {
        self.clear_guarded_ibtc();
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
        self.clear_guarded_ibtc();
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
            self.clear_guarded_ibtc();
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
            self.clear_guarded_ibtc();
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

    /// Targeted invalidation for `Invalidate::{Asid, Va, AllAsidsVa, VaRange, AllAsidsVaRange}`.
    /// Caller handles `Invalidate::All` via `clear_fast()`.
    pub fn invalidate_targeted(&mut self, kind: Invalidate, operand: u64, cpu: &CpuState) {
        let layout = Layout::new(cpu, self.len());
        match kind {
            Invalidate::All => self.clear_all(),
            Invalidate::Asid => {
                let target_asid = cpu.sys.asid(operand);
                if let Some((_, _, tag, _)) = self.guarded_key
                    && tag.is_none_or(|t| t.asid == target_asid)
                {
                    self.guarded_ibtc.invalidate_nonglobal();
                }
                for set in &mut self.sets {
                    if set.matches_asid(target_asid) {
                        set.banks.iter_mut().for_each(TlbBank::invalidate_nonglobal);
                    }
                }
            }
            Invalidate::VaRange | Invalidate::AllAsidsVaRange => {
                let Some(range) = TlbiRange::decode(operand) else {
                    self.clear_all();
                    return;
                };
                let target = (kind == Invalidate::VaRange).then(|| cpu.sys.asid(operand));
                for (index, set) in self.sets.iter_mut().enumerate() {
                    let only_global = target.is_some_and(|a| !set.matches_asid(a));
                    if self.guarded_key.is_some_and(|(i, ..)| i == index) {
                        self.guarded_ibtc.invalidate_pages(
                            range.start,
                            range.tg_shift,
                            range.pages,
                            only_global,
                        );
                    }
                    for bank in &mut set.banks {
                        bank.invalidate_va_range(range, only_global);
                    }
                }
            }
            Invalidate::Va | Invalidate::AllAsidsVa => {
                let target = (kind == Invalidate::Va).then(|| cpu.sys.asid(operand));
                let va = (operand << 12) & 0x00ff_ffff_ffff_ffff;
                let shift = layout.shift(va);
                for (index, set) in self.sets.iter_mut().enumerate() {
                    let only_global = target.is_some_and(|a| !set.matches_asid(a));
                    if self.guarded_key.is_some_and(|(i, ..)| i == index) {
                        self.guarded_ibtc.invalidate_va(va, shift, only_global);
                    }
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
            el0.entries_ptr()
        } else {
            self.empty_sets.as_ptr().cast()
        }
    }
    #[inline]
    pub fn invalidate_if_pa_conflict(&mut self, layout: Layout, pc: u64, pa: u64) {
        let tlb = self.active_tlb_mut();
        if tlb.conflicts_pa(layout, pc, pa) {
            tlb.invalidate_matching_va(pc, layout.shift(pc), false);
        }
    }
}

#[cfg(test)]
#[path = "asid_banks_tests.rs"]
mod tests;
