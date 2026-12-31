//! Lazy ASID ways, each with separate EL0 and EL1 PAN banks. A live ASID
//! owns at most one way, even when its TTBR0 root changes.
use super::{Entry, FastTlb, Layout, Slot, asid, scan_bits};
use crate::jit::abi::{IBTC_LEN, IbtcEntry, ibtc_slot};
use crate::jit::engine::IbtcContext;
use crate::jit::ram::Ram;
use crate::{CpuState, Invalidate};

pub(in crate::jit) const ASID_WAYS: usize = 32;
const IBTC_WORDS: usize = IBTC_LEN / 64;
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

#[inline]
fn asid_tag(cpu: &CpuState) -> Option<(u16, u64)> {
    let sys = &cpu.sys;
    let mmu = sys.sctlr_el1 & 1 != 0;
    let a1 = sys.tcr_el1 & (1 << 22) != 0;
    (mmu && !a1).then(|| (sys.asid(sys.ttbr0_el1), sys.ttbr0_el1))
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
    ibtc: Box<[IbtcEntry; IBTC_LEN]>,
    ibtc_occupied: [u64; IBTC_WORDS],
    ibtc_lower_or_nonglobal: [u64; IBTC_WORDS],
    ibtc_global: [u64; IBTC_WORDS],
    ibtc_has_occupied: bool,
    ibtc_has_lower_or_nonglobal: bool,
    ibtc_has_block: [bool; 2],
    ibtc_ctx: Option<IbtcContext>,
}

impl TlbBank {
    fn new(count: usize) -> Self {
        Self {
            tlb: FastTlb::new(count),
            ibtc: Box::new([IbtcEntry::EMPTY; IBTC_LEN]),
            ibtc_occupied: [0; IBTC_WORDS],
            ibtc_lower_or_nonglobal: [0; IBTC_WORDS],
            ibtc_global: [0; IBTC_WORDS],
            ibtc_has_occupied: false,
            ibtc_has_lower_or_nonglobal: false,
            ibtc_has_block: [false; 2],
            ibtc_ctx: None,
        }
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
        pc != IbtcEntry::EMPTY.pc && {
            let e = self.ibtc[ibtc_slot(pc)];
            e.pc == pc && e.target == target
        }
    }

    #[inline]
    fn clear_ibtc_slot(&mut self, slot: usize) {
        self.ibtc[slot] = IbtcEntry::EMPTY;
        let (w, bit) = (slot >> 6, 1u64 << (slot & 63));
        self.ibtc_occupied[w] &= !bit;
        self.ibtc_lower_or_nonglobal[w] &= !bit;
        self.ibtc_global[w] &= !bit;
    }

    fn clear_ibtc(&mut self) {
        if !self.ibtc_has_occupied {
            self.ibtc_has_block = [false; 2];
            return;
        }
        for w in 0..IBTC_WORDS {
            let bits = std::mem::take(&mut self.ibtc_occupied[w]);
            if bits == 0 {
                continue;
            }
            self.ibtc_lower_or_nonglobal[w] = 0;
            self.ibtc_global[w] = 0;
            scan_bits(bits, w << 6, |slot, _| self.ibtc[slot] = IbtcEntry::EMPTY);
        }
        self.ibtc_has_occupied = false;
        self.ibtc_has_lower_or_nonglobal = false;
        self.ibtc_has_block = [false; 2];
    }

    fn clear_all(&mut self) {
        self.tlb.clear_all_and_reset_ctx();
        self.clear_ibtc();
        self.ibtc_ctx = None;
    }

    fn install_ibtc(&mut self, pc: u64, target: u64, global: bool, is_block: bool) {
        let slot = ibtc_slot(pc);
        if target == 0 || pc == IbtcEntry::EMPTY.pc {
            self.clear_ibtc_slot(slot);
            return;
        }
        self.ibtc[slot] = IbtcEntry { pc, target };
        let (w, bit) = (slot >> 6, 1u64 << (slot & 63));
        self.ibtc_occupied[w] |= bit;
        self.ibtc_has_occupied = true;
        let upper = pc & (1 << 55) != 0;
        self.ibtc_has_block[usize::from(upper)] |= is_block;
        if global {
            self.ibtc_global[w] |= bit;
        } else {
            self.ibtc_global[w] &= !bit;
        }
        if !upper || !global {
            self.ibtc_lower_or_nonglobal[w] |= bit;
            self.ibtc_has_lower_or_nonglobal = true;
        } else {
            self.ibtc_lower_or_nonglobal[w] &= !bit;
        }
    }

    fn invalidate_ibtc_pc(&mut self, pc: u64) {
        if pc != IbtcEntry::EMPTY.pc {
            let slot = ibtc_slot(pc);
            if self.ibtc[slot].pc == pc {
                self.clear_ibtc_slot(slot);
            }
        }
    }

    fn prune_ibtc(
        &mut self,
        select: impl Fn(&Self, usize) -> u64,
        mut drop_pc: impl FnMut(u64) -> bool,
    ) {
        let (mut any_occ, mut any_ng) = (false, false);
        for w in 0..IBTC_WORDS {
            let bits = select(self, w);
            scan_bits(bits, w << 6, |slot, _| {
                if drop_pc(self.ibtc[slot].pc) {
                    self.clear_ibtc_slot(slot);
                }
            });
            any_occ |= self.ibtc_occupied[w] != 0;
            any_ng |= self.ibtc_lower_or_nonglobal[w] != 0;
        }
        self.ibtc_has_occupied = any_occ;
        self.ibtc_has_lower_or_nonglobal = any_ng;
        if !any_occ {
            self.ibtc_has_block = [false; 2];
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

    fn invalidate_va(&mut self, va: u64, shift: u8, only_global: bool) {
        self.tlb.invalidate_va(va, only_global);
        if !self.ibtc_has_occupied {
            return;
        }
        let upper = va & (1 << 55) != 0;
        let half_has_block = self.ibtc_has_block[usize::from(upper)];
        let target_page = (va & 0x00ff_ffff_ffff_ffff) >> shift;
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
                ((pc & 0x00ff_ffff_ffff_ffff) >> shift) == target_page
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
    tag: Option<(u16, u64)>,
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
            Some((set_asid, _)) => set_asid == asid,
            None => self
                .banks
                .iter()
                .any(|b| b.tlb.context_asid().is_some_and(|a| a == asid)),
        }
    }
}

pub(in crate::jit) struct FastTlbBanks {
    sets: Vec<AsidBankSet>,
    asid_hint: [u8; 64],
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
            asid_hint: [u8::MAX; 64],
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
    fn find_asid(&self, asid: u16) -> Option<usize> {
        let i = usize::from(self.asid_hint[usize::from(asid) & 63]);
        let matches = |s: &AsidBankSet| s.tag.is_some_and(|t| t.0 == asid);
        if self.sets.get(i).is_some_and(matches) {
            Some(i)
        } else {
            self.sets.iter().position(matches)
        }
    }
    fn retag(&mut self, i: usize, tag: Option<(u16, u64)>) {
        if let Some((old, _)) = self.sets[i].tag {
            let hint = &mut self.asid_hint[usize::from(old) & 63];
            if *hint == i as u8 {
                *hint = u8::MAX;
            }
        }
        self.sets[i].tag = tag;
        if let Some((asid, _)) = tag {
            self.asid_hint[usize::from(asid) & 63] = i as u8;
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
        if let Some(tag) = asid_tag(cpu) {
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
        &self.active_bank().ibtc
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
        stats: &mut crate::jit::JitStats,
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
    pub fn cached(&self, tag: (u16, u64), mut ctx: IbtcContext) -> Option<(usize, usize)> {
        let i = self.find_asid(tag.0)?;
        if self.sets[i].tag != Some(tag) {
            return None;
        }
        // SVC/ERET resolve before CPU commit. Use the destination UAO for code matching.
        ctx.mode.uao = ctx.uao;
        let b = bank_index(ctx.el, ctx.pan);
        self.sets[i].banks[b]
            .matches(self.active_tlb(), tag.0, ctx)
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
        self.asid_hint.fill(u8::MAX);
        (self.active_set, self.lru_clock) = (0, 0);
    }
    /// Evicts `page` across every cached ASID way and privilege/PAN bank so publishing a
    /// compiled code page strips writable fast-path tags even in inactive cached ASIDs.
    pub fn evict_physical_page_all(&mut self, page: u64) {
        self.for_each_bank(|bank| bank.tlb.evict_physical_page(page));
    }

    /// Handles `MSR TTBR0_EL1`: O(1) switch on `(asid, ttbr0_el1)` cache hit, same-ASID
    /// lower/non-global refresh on `ttbr0_el1` reuse, or LRU eviction preserving global `TTBR1`.
    pub fn on_ttbr0_write(&mut self, cpu: &CpuState, old_ttbr0: u64) {
        let new_ttbr0 = cpu.sys.ttbr0_el1;
        if new_ttbr0 == old_ttbr0 {
            return;
        }
        let Some(tag) = asid_tag(cpu) else {
            self.active_set = 0;
            self.retag(0, None);
            self.sets[0].invalidate_lower(asid(cpu), false);
            return;
        };
        if self.sets[self.active_set].tag.is_none() {
            self.retag(self.active_set, Some((cpu.sys.asid(old_ttbr0), old_ttbr0)));
            self.touch_set(self.active_set);
        }
        let idx = self.find_asid(tag.0).unwrap_or_else(|| self.allocate_way());
        if self.sets[idx].tag != Some(tag) {
            self.sets[idx].invalidate_lower(tag.0, true);
            self.retag(idx, Some(tag));
        }
        self.active_set = idx;
        self.touch_set(idx);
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
                // Only the unbanked regime (MMU off or A1) can have a live
                // untagged context. It always uses way zero.
                let idx = self
                    .find_asid(target_asid)
                    .or_else(|| self.sets[0].matches_asid(target_asid).then_some(0));
                if let Some(i) = idx {
                    self.sets[i]
                        .banks
                        .iter_mut()
                        .for_each(TlbBank::invalidate_nonglobal);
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
mod tests {
    use super::*;

    #[test]
    fn lazy_growth_and_colliding_hints_survive_retag_and_reset() {
        let mut banks = FastTlbBanks::new(64);
        let mut cpu = CpuState::default();
        cpu.sys.sctlr_el1 = 1;
        cpu.sys.ttbr0_el1 = 1 << 48;
        banks.select(&cpu);
        assert_eq!(banks.sets.len(), 1);
        let mut switch = |banks: &mut FastTlbBanks, asid: u64, root| {
            let old = cpu.sys.ttbr0_el1;
            cpu.sys.ttbr0_el1 = (asid << 48) | root;
            banks.on_ttbr0_write(&cpu, old);
        };
        for i in 1..ASID_WAYS {
            switch(&mut banks, i as u64 + 1, 0);
            assert_eq!(banks.sets.len(), i + 1);
        }
        switch(&mut banks, 1, 0);
        switch(&mut banks, 65, 0);
        assert_eq!(banks.find_asid(2), None);
        assert_eq!(banks.find_asid(65), Some(1));
        switch(&mut banks, 1, 0x4000);
        assert_eq!(banks.active_set, 0);
        assert_eq!(banks.sets[0].tag, Some((1, (1 << 48) | 0x4000)));
        assert_eq!(banks.sets.iter().filter(|s| s.matches_asid(1)).count(), 1);
        assert_eq!(banks.find_asid(65), Some(1));
        banks.clear_all();
        assert!(banks.asid_hint.iter().all(|&h| h == u8::MAX));
        assert!(banks.sets.iter().all(|s| s.tag.is_none()));
        for i in 1..=ASID_WAYS {
            switch(&mut banks, i as u64, 0);
        }
        assert_eq!(banks.sets.len(), ASID_WAYS);
    }
}
