//! Slow-step TLB refill, targeted TLBI dispatch, and MMU snapshot helpers.
pub(crate) use super::asid_banks::FastTlbBanks;
use super::{ATOMIC, BLOCK, EXCLUSIVE, GLOBAL, IC_CLEAN, Layout, READ, Slot, WRITE, asid};
use crate::engine::Tier1JitEngine;
use crate::probe::Invalidation;
use crate::ram::{CodeWindows, JitPlatform, RamExt, Window};
use fyrun_arm64::native::{SCTLR_TLB_MASK, Tag, is_pac_hvc_fn};
use fyrun_arm64::{
    AccessKind, ExecutionStats, Instruction, Interpreter, Invalidate, Platform, StepOutcome,
};
use fyrun_arm64::{IcKind, LocalIc};

pub(crate) struct Page {
    asid: u32,
    pub pa: u64,
    pub mask: u64,
    pub flags: u32,
    pub global: bool,
    pub block: bool,
}

impl Page {
    // Read the exact translation that the reference access just used. Never
    // walk again, speculatively access devices or promote a failed access.
    pub fn lookup<P: Platform>(vm: &Interpreter<P>, va: u64, layout: Layout) -> Option<Self> {
        Self::lookup_for(vm, va, layout, vm.state().pstate.el)
    }

    pub fn lookup_for<P: Platform>(
        vm: &Interpreter<P>,
        va: u64,
        layout: Layout,
        el: u8,
    ) -> Option<Self> {
        let sys = &vm.state().sys;
        if sys.sctlr_el1 & 1 == 0 {
            return Some(Self {
                asid: 0,
                pa: va & !4095,
                mask: !4095,
                flags: READ | WRITE,
                global: true,
                block: false,
            });
        }
        let cur_asid = asid(vm.state());
        let m = soft_lookup(
            vm.soft_tlb(),
            vm.state(),
            va,
            layout,
            el,
            cur_asid,
            AccessKind::Read,
        )?;
        let mask = u64::MAX << layout.shift(va);
        Some(Self {
            asid: u32::from(cur_asid),
            pa: m.base,
            mask,
            flags: if m.device {
                0
            } else {
                (u32::from(m.read) * READ) | (u32::from(m.write) * WRITE)
            },
            global: m.global,
            block: m.level < 3,
        })
    }

    pub fn slot(&self, va: u64, ram: Window, code: bool, ic_clean: bool) -> Slot {
        let rw = self.flags
            & if code || !ram.write {
                READ
            } else {
                READ | WRITE
            };
        let extra = if rw != 0 {
            (u32::from(self.global) * GLOBAL)
                | (u32::from(self.block) * BLOCK)
                | (u32::from(ic_clean && rw & READ != 0) * IC_CLEAN)
        } else {
            0
        };
        Slot {
            tag: va & self.mask,
            mask: self.mask,
            pa: self.pa,
            asid: self.asid,
            flags: rw | extra,
        }
    }
}

/// Returns `(global, is_block)` for the fetched instruction page from `SoftTlb`.
pub(crate) fn fetch_page_attrs(
    soft: Option<&fyrun_arm64::native::SoftTlb>,
    cpu: &fyrun_arm64::CpuState,
    pc: u64,
    layout: Layout,
) -> (bool, bool) {
    if cpu.sys.sctlr_el1 & 1 == 0 {
        return (true, false);
    }
    fetch_mapping(soft, cpu, pc, layout, asid(cpu))
        .map_or((false, false), |m| (m.global, m.level < 3))
}

fn soft_lookup(
    soft: Option<&fyrun_arm64::native::SoftTlb>,
    cpu: &fyrun_arm64::CpuState,
    va: u64,
    layout: Layout,
    el: u8,
    asid: u16,
    kind: AccessKind,
) -> Option<fyrun_arm64::native::Mapping> {
    let upper = va & (1 << 55) != 0;
    let normalized = if cpu.sys.tbi(upper, kind == AccessKind::Fetch) {
        fyrun_arm64::native::sign(va, 56)
    } else {
        va
    };
    let shift = layout.shift(va);
    let tag = Tag {
        page: normalized & (u64::MAX << shift),
        shift,
        regime: Tag::regime(el, cpu.pan),
        asid,
    };
    soft?.lookup(tag, kind, &mut ExecutionStats::default())
}

pub(crate) fn fetch_mapping(
    soft: Option<&fyrun_arm64::native::SoftTlb>,
    cpu: &fyrun_arm64::CpuState,
    pc: u64,
    layout: Layout,
    asid: u16,
) -> Option<fyrun_arm64::native::Mapping> {
    soft_lookup(
        soft,
        cpu,
        pc,
        layout,
        cpu.pstate.el,
        asid,
        AccessKind::Fetch,
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct MmuSnapshot {
    pstate: (u8, bool, bool),
    pub ttbr0: u64,
    pub ttbr1: u64,
    sctlr: u64,
    tcr: u64,
    mair: u64,
    cpacr: u64,
    cntkctl: u64,
    invalidations: u64,
}

impl MmuSnapshot {
    pub(crate) fn capture<P: Platform>(vm: &Interpreter<P>) -> Self {
        let (c, s) = (vm.state(), &vm.state().sys);
        Self {
            pstate: (c.pstate.el, c.pan, c.uao),
            ttbr0: s.ttbr0_el1,
            ttbr1: s.ttbr1_el1,
            sctlr: s.sctlr_el1,
            tcr: s.tcr_el1,
            mair: s.mair_el1,
            cpacr: s.cpacr_el1,
            cntkctl: s.cntkctl_el1,
            invalidations: vm.stats().tlb_invalidations,
        }
    }
}

impl<P: JitPlatform> Tier1JitEngine<P> {
    fn tlbi_changed(&self) -> bool {
        self.vm
            .platform()
            .tlbi_sync()
            .is_some_and(|h| h.epoch() != self.remote_tlbi_epoch)
    }

    fn allow_fast_write(&self, smp: bool) -> bool {
        !smp || (self.vm.platform().exclusive_monitor().is_some()
            && self.vm.platform().tlbi_sync().is_some())
    }

    fn allow_ic_ivau(&self, smp: bool) -> bool {
        // Only a shared arena observes every peer's publications and dirty
        // pages. Its read lock pins that state from cursor sync through RX.
        // FastTlb::bind clears tags on UP/SMP changes, and the arena and hub
        // are fixed for the engine lifetime.
        !smp || (!self.has_private_cache() && self.tlbi_sync.is_some())
    }

    pub(crate) fn apply_tlbi(&mut self, kind: Invalidate, operand: u64) {
        if kind == Invalidate::All {
            self.clear_fast();
        } else {
            self.fast
                .invalidate_targeted(kind, operand, self.vm.state());
        }
    }

    fn refill_firmware_slot(&mut self, va: u64, len: u64, load: bool) -> bool {
        let Some(fw_win) = self.fw_window else {
            return false;
        };
        if self.tlbi_changed() {
            self.sync_remote_coherence();
            return true;
        }
        let layout = self.layout();
        let Some(page) = Page::lookup(&self.vm, va, layout) else {
            return false;
        };
        let Some(page_size) = (!page.mask)
            .checked_add(1)
            .and_then(|n| usize::try_from(n).ok())
        else {
            return false;
        };
        let Some(index) = fw_win.index(page.pa, page_size) else {
            return false;
        };
        if self
            .fast
            .active_tlb_mut()
            .reject_span(layout, va, len, page.flags == 0)
        {
            return true;
        }
        let smp = self.vm.platform().is_smp();
        let (code, ic_clean) =
            self.cache
                .data_page_state(page.pa, page.mask, self.allow_ic_ivau(smp));
        let Some(mut ram) = self.vm.platform().ram() else {
            if !load {
                self.clear_fast();
            } else {
                self.fast
                    .active_tlb_mut()
                    .invalidate_matching_va(va, layout.shift(va), false);
            }
            return true;
        };
        let mut fw_opt = self.vm.platform().firmware_ram();
        let windows = CodeWindows::new(&ram, fw_opt.as_ref());
        let fw_ptr = ram.extra_code_pointer(fw_opt.as_mut());
        self.fast
            .bind(self.vm.state(), smp, &mut ram, &mut self.stats);
        if self.window != Some(windows.primary)
            || self.fw_window != windows.secondary
            || self.fw_ptr != fw_ptr
        {
            self.clear_native();
            (self.window, self.fw_window, self.fw_ptr) =
                (Some(windows.primary), windows.secondary, fw_ptr);
            return true;
        }
        let host = fw_ptr
            .map(|p| p.wrapping_add(index) as u64)
            .filter(|&h| (fw_win.base | h) & 7 == 0);
        let mut slot = page.slot(va, fw_win, code, ic_clean);
        if !self.allow_fast_write(smp) {
            slot.flags &= !WRITE;
        }
        if self.tlbi_changed() {
            self.sync_remote_coherence();
            return true;
        }
        let can_install =
            host.is_some() && slot.flags & (READ | WRITE) != 0 && (load || slot.flags & WRITE != 0);
        if let Some(host) = host.filter(|_| can_install) {
            self.fast.active_tlb_mut().install_set_entry(
                layout.set_index(va),
                slot.entry(host),
                slot.flags as u8,
            );
        } else if !load {
            self.clear_fast();
        } else {
            self.fast
                .active_tlb_mut()
                .invalidate_matching_va(va, layout.shift(va), false);
        }
        true
    }

    fn refill(&mut self, va: u64, len: u64, load: bool, exclusive: bool, unprivileged: bool) {
        if self.tlbi_changed() {
            self.sync_remote_coherence();
            return;
        }
        let layout = self.layout();
        let el = if unprivileged {
            0
        } else {
            self.vm.state().pstate.el
        };
        let Some(page) = Page::lookup_for(&self.vm, va, layout, el) else {
            self.clear_fast();
            return;
        };
        let smp = self.vm.platform().is_smp();
        let (code, ic_clean) =
            self.cache
                .data_page_state(page.pa, page.mask, self.allow_ic_ivau(smp));
        let page_size = (!page.mask + 1) as usize;
        let reject = page.flags == 0
            || (!code
                && self.vm.state().sys.sctlr_el1 & 1 == 0
                && self
                    .window
                    .is_some_and(|w| w.index(page.pa, page_size).is_none()));
        if self
            .fast
            .data_tlb_mut(unprivileged)
            .reject_span(layout, va, len, reject)
        {
            return;
        }
        let entry = self.vm.platform().ram().and_then(|mut ram| {
            self.fast
                .bind(self.vm.state(), smp, &mut ram, &mut self.stats);
            self.window
                .filter(|&w| w == ram.window())
                .map(|w| page.slot(va, w, code, ic_clean))
        });
        if !load && entry.is_none() {
            self.clear_fast();
        } else if let Some(mut entry) = entry {
            if !self.allow_fast_write(smp) {
                entry.flags &= !WRITE;
            }
            if entry.flags & WRITE != 0
                && self
                    .vm
                    .platform()
                    .is_ram_pa(fyrun_types::Gpa(page.pa), page_size)
            {
                entry.flags |= ATOMIC;
                if (exclusive || self.vm.platform().exclusive_monitor().is_some())
                    && entry.flags & READ != 0
                {
                    entry.flags |= EXCLUSIVE;
                }
            }
            if self.tlbi_changed() {
                self.sync_remote_coherence();
                return;
            }
            self.fast.data_tlb_mut(unprivileged).install(layout, entry);
        } else {
            self.fast.data_tlb_mut(unprivileged).invalidate_matching_va(
                va,
                layout.shift(va),
                false,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn finish_slow_step(
        &mut self,
        insn: Option<Instruction>,
        access: Option<(fyrun_arm64::Transfer, u64)>,
        atomic: Option<(u8, u64, bool, bool)>,
        tlbi_op: Option<(Invalidate, u64)>,
        prev_mmu: MmuSnapshot,
        prev_x0: u64,
        out: StepOutcome,
    ) {
        let replay = self.sync_remote_coherence();
        if replay == Invalidation::Full {
            self.fast.select(self.vm.state());
            return;
        }
        let mut write_hits = [0u64; 2];
        let mut write_hit_count = 0usize;
        if self.vm.writes_hit(|pa| {
            if self.cache.has_code(pa, !4095) && write_hit_count < write_hits.len() {
                write_hits[write_hit_count] = pa;
                write_hit_count += 1;
            }
            false
        }) {
            self.clear_native();
            self.fast.select(self.vm.state());
            return;
        }
        let mut write_evicted = false;
        for &pa in &write_hits[..write_hit_count] {
            write_evicted |= self.evict_code_granule(pa, true);
        }
        let ic_evicted = match self.vm.local_ic() {
            LocalIc::None => false,
            LocalIc::All => {
                self.clear_native();
                self.fast.select(self.vm.state());
                return;
            }
            LocalIc::Page(pa) => self.evict_code_granule(pa, false),
        };
        self.fast.select(self.vm.state());
        // Only a full FastTlb+IBTC wipe (`Fast`) subsumes local TLBI / sysreg flushes.
        // Targeted remote TLBI/IC (`Page`, `write_evicted`, `ic_evicted`) leaves other
        // FastTlb entries intact, so local TLBI and TTBR0/sysreg invalidations must run.
        if replay == Invalidation::Fast {
            return;
        }
        if out != StepOutcome::Exception
            && let Some(Instruction::System {
                read: false,
                register: reg @ (0xc100 | 0xc101),
                ..
            }) = insn
        {
            if reg == 0xc100 {
                self.fast.on_ttbr0_write(self.vm.state(), prev_mmu.ttbr0);
            } else if self.fast.on_ttbr1_write(self.vm.state(), prev_mmu.ttbr1) {
                self.stats.fast_invalidations += 1;
            }
            return;
        }
        if out != StepOutcome::Exception
            && let Some((kind, operand)) = tlbi_op
        {
            self.apply_tlbi(kind, operand);
            return;
        }
        let pac_hvc_only = insn == Some(Instruction::Hvc(0))
            && is_pac_hvc_fn(prev_x0)
            && out == StepOutcome::Retired
            && matches!(replay, Invalidation::None | Invalidation::Skipped)
            && !write_evicted
            && !ic_evicted
            && self.vm.local_ic() == LocalIc::None
            && !self.vm.writes_hit(|_| true)
            && MmuSnapshot::capture(&self.vm) == prev_mmu;
        // UAO and alignment/EL0 access checks specialize the block context.
        // Dispatch syncs the corresponding IBTC before native re-entry.
        let must_flush = out != StepOutcome::Exception
            && match insn {
                None | Some(Instruction::Smc(_)) => true,
                Some(Instruction::Hvc(_)) => !pac_hvc_only,
                Some(Instruction::System {
                    read: false,
                    register,
                    ..
                }) => {
                    let sys = &self.vm.state().sys;
                    match register {
                        0xc080 => (prev_mmu.sctlr ^ sys.sctlr_el1) & SCTLR_TLB_MASK != 0,
                        0xc102 => prev_mmu.tcr != sys.tcr_el1,
                        0xc510 => prev_mmu.mair != sys.mair_el1,
                        0xc082 | 0xc708 => true,
                        _ => false,
                    }
                }
                _ => false,
            };
        if must_flush {
            self.clear_fast();
        } else if out != StepOutcome::Exception && !write_evicted {
            // Our own IVAU broadcast can evict code during replay. Refill
            // after both evictions, even then. A concurrent TLBI has already
            // removed the SoftTlb mapping, so lookup cannot resurrect it.
            let maintenance = match insn {
                Some(Instruction::Ic {
                    kind: IcKind::Va,
                    rt,
                    shareable: true,
                }) if self.allow_ic_ivau(self.vm.platform().is_smp()) => Some((rt, true)),
                _ if replay == Invalidation::Page || ic_evicted => return,
                Some(Instruction::Dc {
                    rt,
                    invalidate_only,
                }) => Some((rt, !invalidate_only)),
                _ => None,
            };
            if let Some((t, va)) = access {
                let len = match insn {
                    Some(Instruction::MemExt(fyrun_arm64::MemExt::Structure {
                        count,
                        bytes,
                        interleaved: false,
                        lane: None,
                        replicate: false,
                        ..
                    })) => u64::from(count) * u64::from(bytes),
                    _ => u64::from(t.bytes) * if t.second.is_some() { 2 } else { 1 },
                };
                let unprivileged = t.index == fyrun_arm64::Index::Unprivileged;
                if unprivileged || !self.refill_firmware_slot(va, len, t.load) {
                    self.refill(va, len, t.load, false, unprivileged);
                }
            } else if let Some(a @ (bytes, va, load, exclusive)) = atomic {
                let tlb = self.fast.active_tlb();
                self.stats.fast_misses += u64::from(tlb.atomic_miss(self.layout(), a));
                self.refill(va, u64::from(bytes), load, exclusive, false);
            } else if let Some((rt, load)) = maintenance {
                let va = self.vm.state().reg(rt, false);
                if !self.refill_firmware_slot(va, 1, load) {
                    self.refill(va, 1, load, false, false);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
