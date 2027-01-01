pub(crate) mod asid_banks;
pub(crate) mod banks;
mod ibtc;
mod lookup;
use crate::ram::{Ram, RamExt, Window};
use fyrun_arm64::{CpuState, TlbiRange};

pub(crate) const FAST_WAYS: usize = 2;

pub const READ: u32 = 1;
pub const WRITE: u32 = 2;
pub const ATOMIC: u32 = 4;
pub const EXCLUSIVE: u32 = 8;
pub const GLOBAL: u32 = 16;
pub const BLOCK: u32 = 32;
// Readable mapping with no compiled or write-evicted code in its granule.
// SMP requires a shared arena and broadcast synchronization.
// Kept in the existing eligibility byte so Entry remains 32 bytes.
pub const IC_CLEAN: u32 = 64;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Entry {
    pub rd_tag: u64,
    pub wr_tag: u64,
    pub host_delta: u64,
    pub pa_delta: u64,
}
const _: () = assert!(size_of::<Entry>() == 32);

#[repr(C, align(64))]
#[derive(Clone, Copy, Default)]
pub struct TlbSet {
    pub ways: [Entry; FAST_WAYS],
}
const _: () = assert!(size_of::<TlbSet>() == 64 && align_of::<TlbSet>() == 64);

impl Entry {
    fn tag(self) -> u64 {
        self.rd_tag.min(self.wr_tag)
    }
}

impl Default for Entry {
    fn default() -> Self {
        Self {
            rd_tag: u64::MAX,
            wr_tag: u64::MAX,
            host_delta: 0,
            pa_delta: 0,
        }
    }
}

// Physical record used transiently at refill and by exit profiling.
#[derive(Clone, Copy, Default)]
pub(crate) struct Slot {
    pub tag: u64,
    pub mask: u64,
    pub pa: u64,
    pub flags: u32,
    pub asid: u32,
}

impl Slot {
    fn bind(self, ram: Window, ptr: usize) -> Option<Entry> {
        let index = ram.index(self.pa, (!self.mask).checked_add(1)? as usize)?;
        let host = ptr.wrapping_add(index) as u64;
        if (ram.base | host) & 7 != 0 {
            return None;
        }
        Some(self.entry(host))
    }

    pub fn entry(self, host: u64) -> Entry {
        let tag = |flag| match self.flags & flag {
            0 => u64::MAX,
            _ => self.tag,
        };
        Entry {
            rd_tag: tag(READ),
            wr_tag: tag(WRITE),
            host_delta: host.wrapping_sub(self.tag),
            pa_delta: self.pa.wrapping_sub(self.tag),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Context {
    asid: u16,
    el: u8,
    pan: bool,
    mmu: bool,
    smp: bool,
    lower: u8,
    upper: u8,
    ram: Window,
}

pub(crate) fn asid(cpu: &CpuState) -> u16 {
    let sys = &cpu.sys;
    if sys.sctlr_el1 & 1 == 0 {
        0
    } else {
        sys.asid(if sys.tcr_el1 & (1 << 22) != 0 {
            sys.ttbr1_el1
        } else {
            sys.ttbr0_el1
        })
    }
}

#[derive(Default)]
pub(crate) struct FastTlb {
    sets: Vec<TlbSet>,
    pub eligibility: Vec<u8>,
    populated: Vec<u64>,
    nonglobal_or_lower: Vec<u64>,
    // Exact counts fit in the previous summary flags and their padding.
    occupied: u16,
    ng_or_lower: u16,
    pub(super) blocks: [u16; 2],
    // Only allocated when the slow-exit profiler inspects a memory access.
    profile: Vec<Slot>,
    context: Option<Context>,
    ptr: usize,
}

impl std::ops::Index<usize> for FastTlb {
    type Output = Slot;
    fn index(&self, i: usize) -> &Slot {
        &self.profile[i]
    }
}

#[inline]
pub(crate) fn scan_bits(mut bits: u64, base: usize, mut f: impl FnMut(usize, u64)) {
    while bits != 0 {
        let tz = bits.trailing_zeros() as usize;
        f(base + tz, 1u64 << tz);
        bits &= bits - 1;
    }
}

impl FastTlb {
    pub fn new(count: usize) -> Self {
        assert!(count.is_power_of_two() && (FAST_WAYS..=1024).contains(&count));
        let words = count.div_ceil(64);
        Self {
            sets: vec![TlbSet::default(); count / FAST_WAYS],
            eligibility: vec![0; count],
            populated: vec![0; words],
            nonglobal_or_lower: vec![0; words],
            ..Self::default()
        }
    }

    #[inline]
    pub fn entries_ptr(&self) -> *const Entry {
        self.sets.as_ptr().cast()
    }

    #[inline]
    pub fn entry(&self, i: usize) -> &Entry {
        &self.sets[i / FAST_WAYS].ways[i % FAST_WAYS]
    }

    #[inline]
    fn entry_mut(&mut self, i: usize) -> &mut Entry {
        &mut self.sets[i / FAST_WAYS].ways[i % FAST_WAYS]
    }

    // Match the aligned lookup. Reservations, busy stripes and CAS retries
    // can fall back with an eligible translation still in this slot.
    pub fn atomic_miss(
        &self,
        layout: Layout,
        (bytes, va, load, exclusive): (u8, u64, bool, bool),
    ) -> bool {
        let lookup_tag = va & ((u64::MAX << layout.shift(va)) | u64::from(bytes - 1));
        let required = if exclusive { EXCLUSIVE } else { ATOMIC };
        !layout.slots(va).any(|i| {
            let entry = self.entry(i);
            let tag = if load { entry.rd_tag } else { entry.wr_tag };
            tag == lookup_tag && u32::from(self.eligibility[i]) & required != 0
        })
    }

    fn invalidate(&mut self, i: usize) {
        self.set_slot_in_place(i, Entry::default(), 0);
    }

    fn set_slot_in_place(&mut self, i: usize, entry: Entry, flags: u8) {
        let (word, bit) = (i >> 6, 1u64 << (i & 63));
        let old = self.eligibility[i];
        if old & BLOCK as u8 != 0 {
            self.blocks[(self.entry(i).tag() >> 55 & 1) as usize] -= 1;
        }
        *self.entry_mut(i) = entry;
        self.eligibility[i] = flags;
        let half = (entry.tag() >> 55 & 1) as usize;
        self.blocks[half] += u16::from(flags & BLOCK as u8 != 0);
        let ng = flags != 0 && (half == 0 || flags & GLOBAL as u8 == 0);
        let update = |bits: &mut u64, count: &mut u16, present: bool| {
            *count -= u16::from(*bits & bit != 0);
            *count += u16::from(present);
            *bits = (*bits & !bit) | (u64::from(present) * bit);
        };
        update(&mut self.populated[word], &mut self.occupied, flags != 0);
        update(
            &mut self.nonglobal_or_lower[word],
            &mut self.ng_or_lower,
            ng,
        );
    }

    pub(super) fn install_set_entry(&mut self, set: usize, entry: Entry, flags: u8) {
        if flags == 0 {
            return;
        }
        let first = set * FAST_WAYS;
        let old = *self.entry(first);
        // Only refills promote. If Way 0 is empty, preserve an unrelated
        // Way 1 but clear a promoted copy, including its bitmap bits.
        if old.tag() != entry.tag()
            && (self.eligibility[first] != 0 || self.entry(first + 1).tag() == entry.tag())
        {
            self.set_slot_in_place(first + 1, old, self.eligibility[first]);
        }
        self.set_slot_in_place(first, entry, flags);
    }

    pub fn clear_fast(&mut self) {
        if self.occupied == 0 {
            return;
        }
        for w in 0..self.populated.len() {
            let bits = std::mem::take(&mut self.populated[w]);
            if bits == 0 {
                continue;
            }
            self.nonglobal_or_lower[w] = 0;
            scan_bits(bits, w << 6, |i, _| {
                *self.entry_mut(i) = Entry::default();
                self.eligibility[i] = 0;
            });
        }
        self.occupied = 0;
        self.ng_or_lower = 0;
        self.blocks = [0; 2];
    }
    pub fn clear_all_and_reset_ctx(&mut self) {
        self.clear_fast();
        self.context = None;
    }
    pub fn update_asid_after_clear(&mut self, new_asid: u16) {
        self.clear_fast();
        if let Some(ctx) = &mut self.context {
            ctx.asid = new_asid;
        }
    }
    fn prune(&mut self, ng_or_lower: bool, mut drop_slot: impl FnMut(&Entry, u8) -> bool) {
        if ng_or_lower && self.ng_or_lower == 0 {
            return;
        }
        for w in 0..self.populated.len() {
            let bits = if ng_or_lower {
                self.nonglobal_or_lower[w]
            } else {
                self.populated[w]
            };
            scan_bits(bits, w << 6, |i, _| {
                if drop_slot(self.entry(i), self.eligibility[i]) {
                    self.invalidate(i);
                }
            });
        }
    }
    /// Invalidates lower-half (`TTBR0`) and (on ASID change) non-global upper entries.
    pub fn invalidate_lower_and_nonglobal(&mut self, new_asid: u16, asid_changed: bool) {
        self.prune(true, |e, _| asid_changed || e.tag() & (1 << 55) == 0);
        if let Some(ctx) = &mut self.context {
            ctx.asid = new_asid;
        }
    }
    /// Invalidates only non-global entries (for targeted `TLBI ASIDE1`).
    pub fn invalidate_nonglobal(&mut self) {
        self.prune(true, |_, flags| flags & (GLOBAL as u8) == 0);
    }
    /// Targeted `TLBI VAE1` / `VAAE1`. Uses O(1) granule eviction unless that half holds a block.
    pub fn invalidate_va(&mut self, va: u64, only_global: bool) {
        let (Some(ctx), true) = (self.context, self.occupied != 0) else {
            return;
        };
        let upper = va & (1 << 55) != 0;
        if self.blocks[usize::from(upper)] != 0 {
            self.prune(false, |e, f| {
                let same_half = (e.tag() & (1 << 55) != 0) == upper;
                same_half && (!only_global || f & GLOBAL as u8 != 0)
            });
            return;
        }
        let shift = if upper { ctx.upper } else { ctx.lower };
        self.invalidate_matching_va(va, shift, only_global);
    }

    // A rejected refill must remove stale translations for the access, but
    // must not evict unrelated pages that happen to share either set.
    fn reject_span(&mut self, layout: Layout, va: u64, len: u64, reject: bool) -> bool {
        let end = va.wrapping_add(len.saturating_sub(1));
        let shift = layout.shift(va);
        let crosses = (va ^ end) >> shift != 0;
        if reject || crosses {
            self.invalidate_matching_va(va, shift, false);
            if crosses {
                self.invalidate_matching_va(end, layout.shift(end), false);
            }
        }
        reject || crosses
    }

    fn invalidate_matching_va(&mut self, va: u64, shift: u8, only_global: bool) {
        let key = asid_banks::page_key(va, shift);
        let set = key as usize & (self.sets.len() - 1);
        for i in set_slots(set) {
            let f = self.eligibility[i];
            if f != 0
                && (!only_global || f & GLOBAL as u8 != 0)
                && asid_banks::page_key(self.entry(i).tag(), shift) == key
            {
                self.invalidate(i);
            }
        }
    }
    pub fn invalidate_va_range(&mut self, range: TlbiRange, only_global: bool) {
        let (Some(ctx), true) = (self.context, self.occupied != 0) else {
            return;
        };
        let half = usize::from(range.upper);
        let shift = if range.upper { ctx.upper } else { ctx.lower };
        if self.blocks[half] == 0 && range.tg_shift == shift && range.pages <= 16 {
            for p in 0..range.pages {
                self.invalidate_matching_va(range.start + (p << shift), shift, only_global);
            }
            return;
        }
        let size = 1u64 << shift;
        self.prune(false, |e, flags| {
            if only_global && flags & GLOBAL as u8 == 0 {
                return false;
            }
            let page = e.tag() & 0x00ff_ffff_ffff_ffff;
            // BLOCK does not distinguish L1 from L2. Keep ordinary pages precise.
            (page & (1 << 55) != 0) == range.upper
                && (flags & BLOCK as u8 != 0 || range.overlaps(page & !(size - 1), size))
        });
    }

    pub fn matches(&self, active: &Self, asid: u16, el: u8, pan: bool) -> bool {
        let Some(mut expected) = active.context else {
            return false;
        };
        (expected.asid, expected.el, expected.pan) = (asid, el, pan);
        self.ptr == active.ptr && self.context == Some(expected)
    }
    pub fn context_asid(&self) -> Option<u16> {
        self.context.map(|c| c.asid)
    }
    pub fn conflicts_pa(&self, layout: Layout, va: u64, pa: u64) -> bool {
        layout.slots(va).any(|i| {
            let slot = self.slot(layout, i);
            self.eligibility[i] != 0 && slot.tag == (va & slot.mask) && slot.pa != (pa & slot.mask)
        })
    }
    // Code is tracked in 4 KiB slices; multiple tags (including TBI aliases) can name it.
    pub fn evict_physical_page(&mut self, page: u64, flags: u32) {
        let (Some(ctx), true) = (self.context, self.occupied != 0) else {
            return;
        };
        self.prune(false, |e, eligibility| {
            let tag = e.tag();
            let shift = if tag & (1 << 55) != 0 {
                ctx.upper
            } else {
                ctx.lower
            };
            u32::from(eligibility) & flags != 0
                && page & (u64::MAX << shift) == tag.wrapping_add(e.pa_delta)
        });
    }

    // Project the active tags into the profiler's physical record format.
    // The profiler reads only this access's index, synchronously in record_exit.
    pub fn prepare_profile(&mut self, layout: Layout, va: u64) {
        let set = layout.set_index(va);
        let tag = va & (u64::MAX << layout.shift(va));
        let i = set_slots(set)
            .find(|&i| self.entry(i).tag() == tag)
            .unwrap_or(set * FAST_WAYS);
        self.profile.resize(self.sets.len(), Slot::default());
        self.profile[set] = self.slot(layout, i);
    }

    fn slot(&self, layout: Layout, i: usize) -> Slot {
        let e = self.entry(i);
        let tag = e.tag();
        Slot {
            tag,
            mask: u64::MAX << layout.shift(tag),
            pa: tag.wrapping_add(e.pa_delta),
            asid: self.context.map_or(0, |ctx| u32::from(ctx.asid)),
            flags: u32::from(self.eligibility[i]),
        }
    }

    pub fn bind(
        &mut self,
        cpu: &CpuState,
        smp: bool,
        ram: &mut Ram<'_>,
        stats: &mut crate::JitStats,
    ) {
        self.bind_for(cpu, smp, ram, stats, cpu.pstate.el, cpu.pan);
    }

    pub fn same_domain_for(&self, other: &Self, el: u8, pan: bool) -> bool {
        self.ptr == other.ptr && self.context == other.context.map(|c| Context { el, pan, ..c })
    }

    pub fn bind_for(
        &mut self,
        cpu: &CpuState,
        smp: bool,
        ram: &mut Ram<'_>,
        stats: &mut crate::JitStats,
        el: u8,
        pan: bool,
    ) {
        let layout = Layout::new(cpu, self.eligibility.len());
        let ctx = Context {
            asid: asid(cpu),
            el,
            pan: el == 1 && pan,
            mmu: cpu.sys.sctlr_el1 & 1 != 0,
            smp,
            lower: layout.lower,
            upper: layout.upper,
            ram: ram.window(),
        };
        let ptr = ram.pointer() as usize;
        match self.context {
            None => {
                // Bank is already clean; bind without counting a flush.
                self.context = Some(ctx);
                self.ptr = ptr;
                return;
            }
            Some(prev) if prev != ctx => {
                self.clear_fast();
                self.context = Some(ctx);
            }
            Some(_) if self.ptr != ptr => {
                // Same GPA window, new backing. Rebuild only populated translations.
                if self.occupied != 0 {
                    for w in 0..self.populated.len() {
                        scan_bits(self.populated[w], w << 6, |i, _| {
                            let slot = self.slot(layout, i);
                            if let Some(entry) = slot.bind(ctx.ram, ptr) {
                                self.set_slot_in_place(i, entry, slot.flags as u8);
                            } else {
                                self.invalidate(i);
                            }
                        });
                    }
                }
            }
            Some(_) => return,
        }
        self.ptr = ptr;
        stats.fast_invalidations += 1;
    }

    pub fn install(&mut self, layout: Layout, slot: Slot) -> bool {
        if slot.flags & (READ | WRITE) != 0
            && let Some(entry) = self.context.and_then(|ctx| slot.bind(ctx.ram, self.ptr))
        {
            self.install_set_entry(layout.set_index(slot.tag), entry, slot.flags as u8);
            return true;
        }
        self.invalidate_matching_va(slot.tag, layout.shift(slot.tag), false);
        false
    }
}

fn set_slots(set: usize) -> std::ops::Range<usize> {
    let base = set * FAST_WAYS;
    base..base + FAST_WAYS
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
pub struct Layout {
    pub mask: usize,
    pub lower: u8,
    pub upper: u8,
    pub check_sp: bool,
    pub check_alignment: bool,
}

impl Layout {
    pub fn new(cpu: &CpuState, len: usize) -> Self {
        assert!(len.is_power_of_two() && len >= FAST_WAYS);
        let (tcr, sctlr) = (cpu.sys.tcr_el1, cpu.sys.sctlr_el1);
        let enabled = sctlr & 1 != 0;
        let pick = |cond| if cond { 14 } else { 12 };
        Self {
            mask: len / FAST_WAYS - 1,
            lower: pick(enabled && tcr >> 14 & 3 == 2),
            upper: pick(enabled && tcr >> 30 & 3 == 1),
            check_alignment: !enabled || sctlr & 2 != 0,
            check_sp: sctlr & if cpu.pstate.el == 0 { 16 } else { 8 } != 0,
        }
    }
    pub fn shift(self, va: u64) -> u8 {
        if va & (1 << 55) != 0 {
            self.upper
        } else {
            self.lower
        }
    }
    #[cfg(test)]
    pub(crate) fn slot_base(self, va: u64) -> usize {
        self.set_index(va) * FAST_WAYS
    }
    fn slots(self, va: u64) -> std::ops::Range<usize> {
        set_slots(self.set_index(va))
    }
    pub fn set_index(self, va: u64) -> usize {
        (va >> self.shift(va)) as usize & self.mask
    }
}

#[cfg(test)]
mod ways_tests;

#[cfg(test)]
mod tests {
    use crate::Tier1JitEngine;
    use fyrun_arm64::{CpuState, Interpreter, TranslationMode};
    use fyrun_machine_arm64::platform::RAM_BASE;
    use fyrun_machine_arm64::{Arm64Machine, Arm64MachineConfig};
    use fyrun_types::{Gpa, GuestMemory, VmmError};

    /// Regression 2b: 2 MiB block mapping (`level == 2`, `blocks[0] != 0`) invalidates
    /// ALL cached 4 KiB slots in that 2 MiB block on `TLBI VAE1`!
    #[test]
    fn tlbi_vae1_on_2mib_block_mapping_invalidates_all_slots_in_block() -> Result<(), VmmError> {
        check_block_remap(0xd508_872c, 0x200)
    }

    #[test]
    fn tlbi_range_inside_block_evicts_slots_outside_the_range() -> Result<(), VmmError> {
        // RVALE1 X12 targets two different 4K subpages in the same 2 MiB block.
        check_block_remap(0xd508_86ac, (1 << 46) | 0x280)
    }

    fn check_block_remap(tlbi: u32, operand: u64) -> Result<(), VmmError> {
        const STEP: u64 = 0x1000;
        let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 8 << 20))?;
        let (blk_a, blk_b, tbl) = (
            RAM_BASE + 0x20_0000,
            RAM_BASE + 0x40_0000,
            RAM_BASE + 0x4_0000,
        );
        let put = |p: u64, v: u64| m.memory().write_gpa(Gpa(p), &v.to_le_bytes());
        // L1 at tbl -> L2 at tbl+0x1000. L2[0] = table (tbl+0x2000) for code; L2[1] = 2 MiB block (blk_a | 0xf01)!
        for (p, v) in [
            (tbl, (tbl + STEP) | 3),
            (tbl + STEP, (tbl + 2 * STEP) | 3),
            (tbl + 2 * STEP, (tbl + 3 * STEP) | 0x703),
            (tbl + STEP + 8, blk_a | 0xf01),
            (blk_a, 0xaaaa_1111),
            (blk_a + 0x1000, 0xaaaa_2222),
            (blk_b, 0xbbbb_1111),
            (blk_b + 0x1000, 0xbbbb_2222),
        ] {
            put(p, v)?;
        }
        // Code: LDR X5,[X10]; LDR X6,[X11]; TLBI with X12; LDR X7,[X10]; LDR X8,[X11]
        let code: Vec<u8> = [0xf940_0145u32, 0xf940_0166, tlbi, 0xf940_0147, 0xf940_0168]
            .iter()
            .flat_map(|w| w.to_le_bytes())
            .collect();
        m.memory().write_gpa(Gpa(tbl + 3 * STEP), &code)?;
        let mut s = CpuState {
            pc: 0,
            ..Default::default()
        };
        (s.sys.sctlr_el1, s.sys.mair_el1) = (1, 0xff);
        s.sys.tcr_el1 = (2 << 32) | (2 << 30) | (25 << 16) | 25;
        s.sys.ttbr0_el1 = (1 << 48) | tbl;
        (s.x[10], s.x[11], s.x[12]) = (0x20_0000, 0x20_1000, (1 << 48) | operand);
        let cfg = m.config().exec_config;
        let mut jit = Tier1JitEngine::new(cfg, m.vcpu_platform(0)?, 0)?;
        let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, m.vcpu_platform(0)?, 0)?;
        jit.replace_state(s.clone())?;
        vm.replace_state(s)?;
        assert_eq!(jit.run(2)?.retired, 2);
        assert_eq!(vm.run(2)?.retired, 2);
        assert_eq!(
            (jit.state().x[5], jit.state().x[6]),
            (0xaaaa_1111, 0xaaaa_2222)
        );
        // Remap L2[1] to 2 MiB block blk_b, then invalidate and reload both subpages.
        put(tbl + STEP + 8, blk_b | 0xf01)?;
        assert_eq!(jit.run(3)?.retired, 3);
        assert_eq!(vm.run(3)?.retired, 3);
        assert_eq!(
            (jit.state().x[7], jit.state().x[8]),
            (0xbbbb_1111, 0xbbbb_2222)
        );
        assert_eq!(jit.state(), vm.state());
        Ok(())
    }
}
