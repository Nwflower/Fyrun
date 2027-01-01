//! Slow-step TLB refill, targeted TLBI dispatch, and MMU snapshot helpers.
pub(crate) use super::asid_banks::FastTlbBanks;
use super::{ATOMIC, BLOCK, EXCLUSIVE, GLOBAL, IC_CLEAN, Layout, READ, Slot, WRITE, asid};
use crate::engine::Tier1JitEngine;
use crate::probe::Invalidation;
use crate::ram::{CodeWindows, JitPlatform, RamExt, Window};
use fyrun_arm64::native::Tag;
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
    regs: [u64; 6],
}

impl MmuSnapshot {
    pub(crate) fn capture<P: Platform>(vm: &Interpreter<P>) -> Self {
        let (c, s) = (vm.state(), &vm.state().sys);
        Self {
            pstate: (c.pstate.el, c.pan, c.uao),
            ttbr0: s.ttbr0_el1,
            ttbr1: s.ttbr1_el1,
            regs: [
                s.sctlr_el1,
                s.tcr_el1,
                s.mair_el1,
                s.cpacr_el1,
                s.cntkctl_el1,
                vm.stats().tlb_invalidations,
            ],
        }
    }
}

fn is_pac_hvc_fn(id: u64) -> bool {
    matches!(
        id,
        0xc100_0000 | 0xc100_0001 | 0xc100_0003 | 0xc100_0004 | 0xc100_0005
    )
}

fn sysreg_flushes_all(id: u16) -> bool {
    matches!(id, 0xc080 | 0xc082 | 0xc102 | 0xc510 | 0xc708 | 0xc214)
}

fn invalidate_span(
    bank: &mut super::FastTlb,
    layout: Layout,
    va: u64,
    len: u64,
    mask: u64,
) -> (usize, bool) {
    let slot = layout.index(va);
    bank.invalidate(slot);
    let end_va = va.wrapping_add(len.saturating_sub(1));
    let crosses = (va ^ end_va) & mask != 0;
    if crosses {
        let end_slot = layout.index(end_va);
        if end_slot != slot {
            bank.invalidate(end_slot);
        }
    }
    (slot, crosses)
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
        let (slot_idx, crosses) =
            invalidate_span(self.fast.active_tlb_mut(), layout, va, len, page.mask);
        if crosses || page.flags == 0 {
            return true;
        }
        let smp = self.vm.platform().is_smp();
        let (code, ic_clean) = self.cache.data_page_state(page.pa, page.mask, smp);
        let Some(mut ram) = self.vm.platform().ram() else {
            if !load {
                self.clear_fast();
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
            self.fast
                .active_tlb_mut()
                .install_entry(slot_idx, slot.entry(host), slot.flags as u8);
        } else if !load {
            self.clear_fast();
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
        let (slot, crosses) = invalidate_span(
            self.fast.data_tlb_mut(unprivileged),
            layout,
            va,
            len,
            page.mask,
        );
        let smp = self.vm.platform().is_smp();
        let (code, ic_clean) = self.cache.data_page_state(page.pa, page.mask, smp);
        let page_size = (!page.mask + 1) as usize;
        if crosses
            || page.flags == 0
            || (!code
                && self.vm.state().sys.sctlr_el1 & 1 == 0
                && self
                    .window
                    .is_some_and(|w| w.index(page.pa, page_size).is_none()))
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
            self.fast.data_tlb_mut(unprivileged).install(slot, entry);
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
        let must_flush = out != StepOutcome::Exception
            && (insn.is_none()
                || matches!(
                    insn,
                    Some(
                        Instruction::Smc(_)
                            | Instruction::MemExt(fyrun_arm64::MemExt::IsaExt(
                                fyrun_arm64::IsaExt::SetUao(_)
                            ))
                    )
                )
                || (matches!(insn, Some(Instruction::Hvc(_))) && !pac_hvc_only)
                || matches!(
                    insn,
                    Some(Instruction::System { read: false, register, .. })
                        if sysreg_flushes_all(register)
                ));
        if must_flush {
            self.clear_fast();
        } else if out != StepOutcome::Exception
            && replay != Invalidation::Page
            && !write_evicted
            && !ic_evicted
        {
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
            } else if let Some(Instruction::Ic {
                kind: IcKind::Va,
                rt,
                shareable: true,
            }) = insn
                && !self.vm.platform().is_smp()
            {
                // A retired IVAU performed an exact read translation without
                // touching the data. Reuse it to seed cold maintenance loops.
                let va = self.vm.state().reg(rt, false);
                if !self.refill_firmware_slot(va, 1, true) {
                    self.refill(va, 1, true, false, false);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::Tier1JitEngine;
    use fyrun_arm64::{CpuState, Interpreter, Invalidate, TranslationMode};
    use fyrun_machine_arm64::platform::{RAM_BASE, machine::Arm64VcpuPlatform};
    use fyrun_machine_arm64::{Arm64Machine, Arm64MachineConfig};
    use fyrun_types::{Gpa, GuestMemory, VmmError};

    type Pair = (
        Tier1JitEngine<Arm64VcpuPlatform>,
        Interpreter<Arm64VcpuPlatform>,
    );
    const KBASE: u64 = 0xffff_ff80_0000_0000;
    const STEP: u64 = 0x1000;

    fn step_both((jit, vm): &mut Pair, n: u64) -> Result<(), VmmError> {
        assert_eq!(jit.run(n)?.retired, n);
        assert_eq!(vm.run(n)?.retired, n);
        Ok(())
    }

    fn write_words(m: &Arm64Machine, pa: u64, words: &[u32]) -> Result<(), VmmError> {
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        m.memory().write_gpa(Gpa(pa), &bytes)
    }

    fn boot_pair(m: &Arm64Machine, mut s: CpuState) -> Result<Pair, VmmError> {
        (s.sys.sctlr_el1, s.sys.mair_el1) = (1, 0xff);
        s.sys.tcr_el1 = (2 << 32) | (2 << 30) | (25 << 16) | 25;
        let cfg = m.config().exec_config;
        let mut jit = Tier1JitEngine::new(cfg, m.vcpu_platform(0)?, 0)?;
        let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, m.vcpu_platform(0)?, 0)?;
        jit.replace_state(s.clone())?;
        vm.replace_state(s)?;
        Ok((jit, vm))
    }

    /// Regression 2a: Targeted local & remote `TLBI ASIDE1` preserves other ASIDs + global `TTBR1`,
    /// and targeted `TLBI VAE1` on a 4K granule preserves unrelated slots.
    #[test]
    fn targeted_local_and_remote_tlbi_aside1_and_vae1_4k() -> Result<(), VmmError> {
        let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20).with_vcpus(2))?;
        let base = RAM_BASE + 0x4_0000;
        let pa = |n: u64| base + n * STEP;
        let put = |p: u64, v: u64| m.memory().write_gpa(Gpa(p), &v.to_le_bytes());
        for r in [0, 8, 16] {
            put(pa(r), pa(r + 1) | 3)?;
            put(pa(r + 1), pa(r + 2) | 3)?;
        }
        // TTBR1: code at pa(3) (KBASE+0), kernel data at pa(4) (KBASE+0x1000)
        // ASID 1 (pa(8)): VA 0x4000 -> pa(11), VA 0x5000 -> pa(12); ASID 2 (pa(16)): VA 0x4000 -> pa(19)
        for (p, v) in [
            (pa(2), pa(3) | 0x703),
            (pa(2) + 8, pa(4) | 0x703),
            (pa(4), 0xaaaa),
            (pa(10) + 32, pa(11) | 0xf03),
            (pa(10) + 40, pa(12) | 0xf03),
            (pa(11), 0x1111),
            (pa(12), 0x1222),
            (pa(18) + 32, pa(19) | 0xf03),
            (pa(19), 0x2222),
            (pa(20), 0x2999),
            (pa(21), 0x1999),
        ] {
            put(p, v)?;
        }
        let (t1, t2) = ((1u64 << 48) | pa(8), (2u64 << 48) | pa(16));
        // Code: LDR X5,[X10]; LDR X6,[X11]; LDR X7,[X12]; B -12
        write_words(
            &m,
            pa(3),
            &[0xf940_0145, 0xf940_0166, 0xf940_0187, 0x17ff_fffd],
        )?;
        let mut s = CpuState {
            pc: KBASE,
            ..Default::default()
        };
        (s.sys.ttbr1_el1, s.sys.ttbr0_el1) = (pa(0), t1);
        (s.x[10], s.x[11], s.x[12]) = (0x4000, 0x5000, KBASE + 0x1000);
        let mut pair = boot_pair(&m, s)?;
        // Warm ASID 1 (0x4000, 0x5000, KBASE+0x1000) and switch to ASID 2 via MSR TTBR0.
        step_both(&mut pair, 4)?;
        // Switch to ASID 2, warm ASID 2, then remap ASID 2's VA 0x4000 -> pa(20) and broadcast ASIDE1 for ASID 2.
        write_words(
            &m,
            pa(3) + 16,
            &[0xd518_2001, 0xf940_0145, 0xd508_8742, 0xd518_2003],
        )?;
        // Run MSR TTBR0(t2); LDR X5,[0x4000]
        for cpu in [pair.0.vm.native_entry().cpu, pair.1.native_entry().cpu] {
            cpu.pc = KBASE + 16;
            (cpu.x[1], cpu.x[2], cpu.x[3]) = (t2, 2 << 48, t1);
        }
        step_both(&mut pair, 2)?;
        assert_eq!(pair.0.state().x[5], 0x2222);
        put(pa(18) + 32, pa(20) | 0xf03)?;
        // Local TLBI ASIDE1 for ASID 2, then MSR TTBR0 back to ASID 1.
        let (inv0, miss0) = (
            pair.0.stats().fast_invalidations,
            pair.0.stats().fast_misses,
        );
        step_both(&mut pair, 2)?;
        assert_eq!(pair.0.stats().fast_invalidations, inv0);
        // Return to KBASE loop in ASID 1: ALL 3 loads (0x4000, 0x5000, kernel) MUST hit with 0 misses!
        (
            pair.0.vm.native_entry().cpu.pc,
            pair.1.native_entry().cpu.pc,
        ) = (KBASE, KBASE);
        step_both(&mut pair, 4)?;
        assert_eq!(
            (
                pair.0.state().x[5],
                pair.0.state().x[6],
                pair.0.state().x[7]
            ),
            (0x1111, 0x1222, 0xaaaa)
        );
        assert_eq!(pair.0.stats().fast_misses, miss0);
        // Remote TLBI VAE1 for ASID 1 VA 0x4000 after remapping 0x4000 -> pa(21):
        // VA 0x4000 sees 0x1999 (1 miss), while VA 0x5000 & kernel STILL hit!
        put(pa(10) + 32, pa(21) | 0xf03)?;
        m.tlbi_broadcast_hub()
            .broadcast_tlbi(Invalidate::Va, (1 << 48) | (0x4000 >> 12));
        let miss1 = pair.0.stats().fast_misses;
        step_both(&mut pair, 4)?;
        assert_eq!(
            (
                pair.0.state().x[5],
                pair.0.state().x[6],
                pair.0.state().x[7]
            ),
            (0x1999, 0x1222, 0xaaaa)
        );
        assert_eq!(pair.0.stats().fast_misses, miss1 + 1);
        assert_eq!(pair.0.stats().fast_invalidations, inv0);
        assert_eq!(pair.0.state(), pair.1.state());
        Ok(())
    }
}
