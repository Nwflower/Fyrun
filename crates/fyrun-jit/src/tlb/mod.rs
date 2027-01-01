pub(crate) mod asid_banks;
pub(crate) mod banks;
mod ibtc;
use crate::ExitEdge;
use crate::abi::{CTX, ELIGIBILITY, FAST};
use crate::emit::x64::{Alu::*, Cc, Encoder, Reg::*, Shift::*};
use crate::ram::{Ram, RamExt, Window};
use fyrun_arm64::CpuState;
use std::mem::offset_of;

pub const READ: u32 = 1;
pub const WRITE: u32 = 2;
pub const ATOMIC: u32 = 4;
pub const EXCLUSIVE: u32 = 8;
pub const GLOBAL: u32 = 16;
pub const BLOCK: u32 = 32;
// Readable UP mapping with no compiled or write-evicted code in its granule.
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
    pub entries: Vec<Entry>,
    pub eligibility: Vec<u8>,
    populated: Vec<u64>,
    nonglobal_or_lower: Vec<u64>,
    has_populated: bool,
    has_nonglobal_or_lower: bool,
    has_block: [bool; 2],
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
        let words = count.div_ceil(64);
        Self {
            entries: vec![Entry::default(); count],
            eligibility: vec![0; count],
            populated: vec![0; words],
            nonglobal_or_lower: vec![0; words],
            ..Self::default()
        }
    }

    // Match the aligned lookup. Reservations, busy stripes and CAS retries
    // can fall back with an eligible translation still in this slot.
    pub fn atomic_miss(
        &self,
        layout: Layout,
        (bytes, va, load, exclusive): (u8, u64, bool, bool),
    ) -> bool {
        let slot = layout.index(va);
        let entry = &self.entries[slot];
        let tag = if load { entry.rd_tag } else { entry.wr_tag };
        let lookup_tag = va & ((u64::MAX << layout.shift(va)) | u64::from(bytes - 1));
        let required = if exclusive { EXCLUSIVE } else { ATOMIC };
        tag != lookup_tag || u32::from(self.eligibility[slot]) & required == 0
    }

    pub fn invalidate(&mut self, i: usize) {
        self.entries[i] = Entry::default();
        self.eligibility[i] = 0;
        let (word, bit) = (i >> 6, 1u64 << (i & 63));
        self.populated[word] &= !bit;
        self.nonglobal_or_lower[word] &= !bit;
    }
    pub fn install_entry(&mut self, i: usize, entry: Entry, flags: u8) {
        if flags == 0 {
            self.invalidate(i);
            return;
        }
        self.entries[i] = entry;
        self.eligibility[i] = flags;
        let (word, bit) = (i >> 6, 1u64 << (i & 63));
        self.populated[word] |= bit;
        self.has_populated = true;
        let upper = entry.rd_tag.min(entry.wr_tag) & (1 << 55) != 0;
        if flags & (BLOCK as u8) != 0 {
            self.has_block[usize::from(upper)] = true;
        }
        if !upper || flags & (GLOBAL as u8) == 0 {
            self.nonglobal_or_lower[word] |= bit;
            self.has_nonglobal_or_lower = true;
        } else {
            self.nonglobal_or_lower[word] &= !bit;
        }
    }
    pub fn clear_fast(&mut self) {
        if !self.has_populated {
            self.has_block = [false; 2];
            return;
        }
        for w in 0..self.populated.len() {
            let bits = std::mem::take(&mut self.populated[w]);
            if bits == 0 {
                continue;
            }
            self.nonglobal_or_lower[w] = 0;
            scan_bits(bits, w << 6, |i, _| {
                self.entries[i] = Entry::default();
                self.eligibility[i] = 0;
            });
        }
        self.has_populated = false;
        self.has_nonglobal_or_lower = false;
        self.has_block = [false; 2];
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
        if ng_or_lower && !self.has_nonglobal_or_lower {
            return;
        }
        let (mut any_pop, mut any_ng) = (false, false);
        for w in 0..self.populated.len() {
            let bits = if ng_or_lower {
                self.nonglobal_or_lower[w]
            } else {
                self.populated[w]
            };
            scan_bits(bits, w << 6, |i, _| {
                if drop_slot(&self.entries[i], self.eligibility[i]) {
                    self.invalidate(i);
                }
            });
            any_pop |= self.populated[w] != 0;
            any_ng |= self.nonglobal_or_lower[w] != 0;
        }
        self.has_populated = any_pop;
        self.has_nonglobal_or_lower = any_ng;
        if !any_pop {
            self.has_block = [false; 2];
        }
    }
    /// Invalidates lower-half (`TTBR0`) and (on ASID change) non-global upper entries.
    pub fn invalidate_lower_and_nonglobal(&mut self, new_asid: u16, asid_changed: bool) {
        self.prune(true, |e, _| {
            asid_changed || e.rd_tag.min(e.wr_tag) & (1 << 55) == 0
        });
        self.has_block[0] = false;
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
        let (Some(ctx), true) = (self.context, self.has_populated) else {
            return;
        };
        let upper = va & (1 << 55) != 0;
        if self.has_block[usize::from(upper)] {
            self.prune(false, |e, f| {
                let same_half = (e.rd_tag.min(e.wr_tag) & (1 << 55) != 0) == upper;
                same_half && (!only_global || f & GLOBAL as u8 != 0)
            });
            if !only_global {
                self.has_block[usize::from(upper)] = false;
            }
            return;
        }
        let shift = if upper { ctx.upper } else { ctx.lower };
        let idx = (va >> shift) as usize & (self.entries.len() - 1);
        let f = self.eligibility[idx];
        if f != 0 && (!only_global || f & (GLOBAL as u8) != 0) {
            self.invalidate(idx);
        }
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
        let i = layout.index(va);
        if self.eligibility[i] == 0 {
            return false;
        }
        let slot = self.slot(layout, i);
        slot.tag == (va & slot.mask) && slot.pa != (pa & slot.mask)
    }
    // Code is tracked in 4 KiB slices; multiple tags (including TBI aliases) can name it.
    pub fn evict_physical_page(&mut self, page: u64, flags: u32) {
        let (Some(ctx), true) = (self.context, self.has_populated) else {
            return;
        };
        self.prune(false, |e, eligibility| {
            let tag = e.rd_tag.min(e.wr_tag);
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
        let i = layout.index(va);
        self.profile.resize(self.entries.len(), Slot::default());
        self.profile[i] = self.slot(layout, i);
    }

    fn slot(&self, layout: Layout, i: usize) -> Slot {
        let e = self.entries[i];
        let tag = e.rd_tag.min(e.wr_tag);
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
        let layout = Layout::new(cpu, self.entries.len());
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
                if self.has_populated {
                    for w in 0..self.populated.len() {
                        scan_bits(self.populated[w], w << 6, |i, _| {
                            let slot = self.slot(layout, i);
                            if let Some(entry) = slot.bind(ctx.ram, ptr) {
                                self.install_entry(i, entry, slot.flags as u8);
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

    pub fn install(&mut self, i: usize, slot: Slot) -> bool {
        let Some(entry) = self.context.and_then(|ctx| slot.bind(ctx.ram, self.ptr)) else {
            return false;
        };
        self.install_entry(i, entry, slot.flags as u8);
        true
    }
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
        let (tcr, sctlr) = (cpu.sys.tcr_el1, cpu.sys.sctlr_el1);
        let enabled = sctlr & 1 != 0;
        let pick = |cond| if cond { 14 } else { 12 };
        Self {
            mask: len - 1,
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
    pub fn index(self, va: u64) -> usize {
        (va >> self.shift(va)) as usize & self.mask
    }
}

impl Encoder {
    // AX is the VA. Leave the matched tag in CX and the entry in R8.
    pub(crate) fn lookup(
        &mut self,
        bytes: u8,
        pair: bool,
        permission: u32,
        layout: Layout,
        misses: &mut crate::exits::Sites,
    ) {
        let last = pair.then_some(bytes);
        self.lookup_span(FAST, bytes, last, permission, layout, misses);
    }

    pub(crate) fn lookup_span(
        &mut self,
        table: i32,
        bytes: u8,
        last: Option<u8>,
        permission: u32,
        layout: Layout,
        misses: &mut crate::exits::Sites,
    ) {
        let scale = size_of::<Entry>().trailing_zeros() as u8;
        let mask = |shift: u8| (u64::MAX << shift) | u64::from(bytes - 1);
        self.mov(R8, Ax, true);
        let mixed = layout.lower != layout.upper;
        if mixed {
            // VA[55] selects both TG and mask, even for top-byte tags.
            self.mov(Dx, Ax, true);
            self.shift(Shl, Dx, 8, true);
            self.imm(Cx, (layout.lower - scale).into());
            self.imm(Dx, (layout.upper - scale).into());
            self.cmov(Cc::Sign, Cx, Dx, false);
            self.imm(R9, mask(layout.lower));
            self.imm(Dx, mask(layout.upper));
            self.cmov(Cc::Sign, R9, Dx, true);
            self.shift_cl(Shr, R8, true);
        } else {
            self.shift(Shr, R8, layout.lower - scale, true);
        }
        self.immediate(And, R8, (layout.mask << scale) as i32);
        let extra = permission & (ATOMIC | EXCLUSIVE | IC_CLEAN);
        if extra != 0 {
            self.mov(Dx, R8, true);
            self.shift(Shr, Dx, scale, true);
            self.alu_mem(Add, Dx, CTX, ELIGIBILITY, true);
            self.mem(false, &[0xf6], 0, Dx, 0, false);
            self.bytes.push(extra as u8);
            misses.push(self.jump(Some(Cc::Equal)), ExitEdge::TlbEligibility);
        }
        self.alu_mem(Add, R8, CTX, table, true);
        let tag = if permission & WRITE != 0 {
            offset_of!(Entry, wr_tag)
        } else {
            offset_of!(Entry, rd_tag)
        };
        // Probe #1 checks VA against entry.{rd_tag|wr_tag} and leaves the matched tag in CX.
        self.mov(Cx, Ax, true);
        if mixed {
            self.alu(And, Cx, R9, true);
        } else {
            self.immediate(And, Cx, mask(layout.lower) as i32);
        }
        self.alu_mem(Cmp, Cx, R8, tag as i32, true);
        misses.push(self.jump(Some(Cc::NotEqual)), ExitEdge::TlbTagOrAlign);
        // Probe #2 checks the end of a pair or unaligned span against CX (including VA wrap).
        if let Some(offset) = last {
            self.lea(Dx, Ax, i32::from(offset));
            if mixed {
                self.alu(And, Dx, R9, true);
            } else {
                self.immediate(And, Dx, mask(layout.lower) as i32);
            }
            self.alu(Cmp, Dx, Cx, true);
            misses.push(self.jump(Some(Cc::NotEqual)), ExitEdge::TlbSpanEnd);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::Tier1JitEngine;
    use fyrun_arm64::{CpuState, Interpreter, TranslationMode};
    use fyrun_machine_arm64::platform::RAM_BASE;
    use fyrun_machine_arm64::{Arm64Machine, Arm64MachineConfig};
    use fyrun_types::{Gpa, GuestMemory, VmmError};

    /// Regression 2b: 2 MiB block mapping (`level == 2`, `has_block[0] == true`) invalidates
    /// ALL cached 4 KiB slots in that 2 MiB block on `TLBI VAE1`!
    #[test]
    fn tlbi_vae1_on_2mib_block_mapping_invalidates_all_slots_in_block() -> Result<(), VmmError> {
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
        // Code: LDR X5,[X10]; LDR X6,[X11]; TLBI VAE1, X12; LDR X7,[X10]; LDR X8,[X11]
        let code: Vec<u8> = [
            0xf940_0145u32,
            0xf940_0166,
            0xd508_872c,
            0xf940_0147,
            0xf940_0168,
        ]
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
        // X10 = blk+0, X11 = blk+0x1000, X12 = TLBI VAE1 operand for blk+0 (different 4K slot than X11!)
        (s.x[10], s.x[11], s.x[12]) = (0x20_0000, 0x20_1000, (1 << 48) | (0x20_0000 >> 12));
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
        // Remap L2[1] to 2 MiB block blk_b, then run TLBI VAE1 on blk+0 and reload BOTH blk+0 & blk+0x1000!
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
