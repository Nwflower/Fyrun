//! Synchronous trap transitions. Resolve the complete destination first.
//! A zero return always retries the original instruction in the interpreter.
use super::abi::{IbtcContext, JitContext, fp_enabled};
use super::tlb::banks::FastTlbBanks;
use super::trampoline::TrampolineArgs;
use fyrun_arm64::{CpuState, ExecutionStats, Instruction, IsaExt, MemExt, Pstate};
use std::sync::atomic::{AtomicU32, Ordering};

pub(super) struct FastTrapState<'a> {
    fast: *mut FastTlbBanks,
    stats: *mut ExecutionStats,
    soft: Option<&'a fyrun_arm64::native::SoftTlb>,
    monitor: &'a fyrun_arm64::atomic::ExclusiveMonitor,
    irq: Option<&'a AtomicU32>,
    context: IbtcContext,
    core_regs: bool,
}

impl<'a> FastTrapState<'a> {
    pub fn new(args: &'a mut TrampolineArgs<'_>, fast: *mut FastTlbBanks) -> Option<Self> {
        let context = args.context;
        if args.traced
            || context.watch
            || !context.mmu
            || (context.smp && !context.mode.lockfree_smp_store)
        {
            return None;
        }
        Some(Self {
            fast,
            stats: std::ptr::from_mut(args.stats),
            soft: args.soft,
            monitor: args.monitor,
            irq: args.irq_pending.as_deref(),
            context,
            core_regs: args.core_regs,
        })
    }

    // Both TTBR halves can contain non-global code. Require an executable
    // destination translation of the same physical granule before continuing.
    fn same_code(&self, cpu: &CpuState, pc: u64, pa: u64, asid: u16) -> bool {
        let layout = self.context.layout;
        let mask = u64::MAX << layout.shift(pc);
        super::tlb::banks::fetch_mapping(self.soft, cpu, pc, layout, asid)
            .is_some_and(|m| m.execute && m.base == pa & mask)
    }

    #[allow(unsafe_code)]
    fn transition(
        &mut self,
        ctx: &mut JitContext,
        cpu: &mut CpuState,
        word: u32,
        pc: u64,
        pa: u64,
    ) -> Option<u64> {
        let sys = &cpu.sys;
        if sys.tcr_el1 & (1 << 22) != 0 || cpu.pstate.el != self.context.el {
            return None;
        }
        if self
            .irq
            .is_some_and(|irq| irq.load(Ordering::Acquire) & ctx.irq_enabled != 0)
        {
            return None;
        }
        cpu.pstate.daif = (ctx.daif_bits >> 6) as u8 & 15;
        cpu.pstate.spsel = ctx.spsel != 0;
        let (mut p, mut ttbr, mut pan, mut uao) = (cpu.pstate, sys.ttbr0_el1, cpu.pan, cpu.uao);
        let (saved, mut svc, mut eret, mut target) = (ctx.spsr_el1, None, false, 1);
        match fyrun_arm64::decode(word).ok()? {
            Instruction::System {
                read: false,
                register,
                rt,
            } if p.el == 1 && self.core_regs => {
                let value = ctx.x.get(usize::from(rt)).copied().unwrap_or(0);
                match register {
                    0xc100 => {
                        if value != ttbr {
                            if sys.asid(value) == sys.asid(ttbr)
                                || !self.same_code(cpu, pc, pa, sys.asid(value))
                            {
                                return None;
                            }
                            ttbr = value;
                        }
                    }
                    0xc213 => pan = value & (1 << 22) != 0,
                    _ => return None,
                }
            }
            Instruction::MemExt(MemExt::IsaExt(IsaExt::SetPan(value))) if p.el == 1 => pan = value,
            Instruction::Svc(imm) if p.el == 0 => {
                svc = Some(imm);
                p = Pstate::default();
                pan |= sys.sctlr_el1 & (1 << 23) == 0;
                uao = false;
                target = (sys.vbar_el1 & !2047) | 0x400;
            }
            op @ (Instruction::Eret
            | Instruction::MemExt(MemExt::IsaExt(IsaExt::EretAuth { .. })))
                if p.el == 1 =>
            {
                eret = true;
                p = Pstate::restore(saved)?;
                pan = saved & (1 << 22) != 0;
                uao = saved & (1 << 23) != 0;
                target = ctx.elr_el1;
                if let Instruction::MemExt(MemExt::IsaExt(IsaExt::EretAuth { key_b })) = op {
                    target = authenticate(ctx, target, key_b)?;
                }
                let upper = target & (1 << 55) != 0;
                let sz = (sys.tcr_el1 >> if upper { 16 } else { 0 }) as u8 & 63;
                let va = if sys.tbi(upper, true) {
                    fyrun_arm64::native::sign(target, 56)
                } else {
                    target
                };
                if target == 0
                    || target & 3 != 0
                    || !(16..=39).contains(&sz)
                    || (if upper { !va } else { va }) >> (64 - sz) != 0
                {
                    return None;
                }
            }
            _ => return None,
        }
        let mut next = self.context;
        (next.el, next.pan, next.uao) = (p.el, p.el == 1 && pan, uao);
        next.layout.check_sp = sys.sctlr_el1 & if p.el == 0 { 16 } else { 8 } != 0;
        next.mode = next.mode.for_state(cpu, p, self.irq.is_some());
        // SAFETY: enter owns the banks. A shared lookup leaves RX pointers valid on bail.
        let tag = super::tlb::asid_banks::BankTag {
            asid: sys.asid(ttbr),
            ttbr0: ttbr,
            ttbr1: sys.ttbr1_el1,
        };
        let slot = unsafe { &*self.fast }.cached(tag, next)?;
        let enabled = super::abi::irq_mask(p.daif);
        if eret {
            if enabled != 0
                && self
                    .irq
                    .is_none_or(|f| f.load(Ordering::Acquire) & enabled != 0)
            {
                return None;
            }
            // Last fallible action. A failed lock has not changed the reservation.
            self.monitor.clear_vcpu(ctx.vcpu).ok()?;
            ctx.refresh_reservations(self.monitor);
        }

        // SAFETY: only this synchronous helper accesses stats until RX returns.
        let stats = unsafe { &mut *self.stats };
        let s = &mut cpu.sys;
        (s.spsr_el1, s.elr_el1, s.esr_el1, s.far_el1) =
            (ctx.spsr_el1, ctx.elr_el1, ctx.esr_el1, ctx.far_el1);
        if let Some(imm) = svc {
            cpu.pstate.nzcv = ctx.nzcv.iter().rev().fold(0, |n, b| (n << 1) | b);
            p.nzcv = cpu.pstate.nzcv;
            let (spsr, elr, esr) = (
                cpu.saved_pstate(),
                pc.wrapping_add(4),
                0x5600_0000 | u64::from(imm),
            );
            (cpu.sys.spsr_el1, cpu.sys.elr_el1, cpu.sys.esr_el1) = (spsr, elr, esr);
            (ctx.spsr_el1, ctx.elr_el1, ctx.esr_el1) = (spsr, elr, esr);
            cpu.ssbs = cpu.sys.sctlr_el1 & (1 << 44) != 0;
            stats.exceptions += 1;
            // SVC consumes budget but does not retire in step_inner_with.
            ctx.retired_base = ctx.retired_base.wrapping_sub(1);
        } else if eret {
            (cpu.dit, cpu.ssbs) = (saved & (1 << 24) != 0, saved & (1 << 12) != 0);
            ctx.nzcv = std::array::from_fn(|i| (p.nzcv >> i) & 1);
        }
        ctx.commit_sp(cpu);
        (cpu.pstate, cpu.sys.ttbr0_el1, cpu.pan, cpu.uao) = (p, ttbr, pan, uao);
        (ctx.sp, ctx.sp_el0, ctx.sp_el1) = (cpu.sp(), cpu.sp_el0, cpu.sp_el1);
        ctx.spsel = u32::from(p.spsel);
        ctx.ttbr0_el1 = ttbr;
        (ctx.daif_bits, ctx.pan_bit) = (u64::from(p.daif & 15) << 6, u64::from(pan) << 22);
        (ctx.irq_enabled, ctx.fp_enabled) = (enabled, u32::from(fp_enabled(cpu)));
        self.context = next;
        // SAFETY: RX is suspended. Replace all derived pointers before resuming it.
        let fast = unsafe { &mut *self.fast };
        fast.activate(slot);
        ctx.bind_bank(fast, false);
        Some(target)
    }
}

#[allow(unsafe_code)]
fn authenticate(ctx: &mut JitContext, ptr: u64, b: bool) -> Option<u64> {
    // SAFETY: enter pins the immutable layouts and exclusively lends the
    // QARMA cache to synchronous helpers. Neither escapes this call.
    let (layouts, cache) = unsafe { (ctx.pauth_layouts.as_ref()?, ctx.qarma.as_mut()?) };
    Some(fyrun_arm64::native::compute_pauth(
        ctx.pauth_policy,
        ctx.sctlr_el1,
        layouts[(ptr >> 55) as usize & 1],
        ctx.keys[usize::from(b)],
        4 + u8::from(b),
        (ptr, ctx.sp),
        |d, m, k| cache.compute(d, m, k),
    ))
}

#[allow(unsafe_code)]
pub(super) extern "C" fn trap(ctx: &mut JitContext, word: u32, pc: u64, pa: u64) -> u64 {
    // SAFETY: enter lends its stationary stack state only until RX returns.
    // Reuse the crypto helper's sole CPU pointer, never a second mutable
    // borrow. Helpers cannot overlap or reenter. The probe leaves state null.
    let Some(state) = (unsafe { ctx.fast_traps.cast::<FastTrapState<'_>>().as_mut() }) else {
        return 0;
    };
    if state.context.mode.check_tlbi {
        // SAFETY: the engine retains this aligned Arc-owned atomic through native return.
        let epoch = unsafe { &*ctx.tlbi_epoch_ptr.cast::<std::sync::atomic::AtomicU64>() };
        if epoch.load(Ordering::Acquire) != ctx.tlbi_seen {
            return 0;
        }
    }
    // SAFETY: the same entry owns this CPU exclusively throughout the call.
    let cpu = unsafe { &mut *ctx.crypto_cpu };
    state.transition(ctx, cpu, word, pc, pa).unwrap_or(0)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::Tier1JitEngine;
    use fyrun_arm64::{El0Trace, Interpreter, PauthPolicy, TranslationMode};
    use fyrun_machine_arm64::platform::{RAM_BASE, machine::Arm64VcpuPlatform};
    use fyrun_machine_arm64::{Arm64Machine, Arm64MachineConfig};
    use fyrun_types::{Gpa, GuestMemory, VmmError};
    use std::sync::Arc;

    mod pan;
    mod sctlr;

    const K: u64 = 0xffff_ff80_0000_0000;
    const U: u64 = 0x4000;
    const ERET: u32 = 0xd69f_03e0;
    const AA: u32 = 0xd69f_0bff;
    const AB: u32 = 0xd69f_0fff;
    const SVC: u32 = 0xd400_0001;
    const PAN0: u32 = 0xd500_409f;
    const PAN1: u32 = 0xd500_419f;
    const EL1T: u32 = 0xd500_40bf;
    const EL1H: u32 = 0xd500_41bf;
    const ADD_SP: u32 = 0x9100_43ff;
    const T1: u64 = (1 << 48) | (RAM_BASE + 0x4000);
    const T2: u64 = (2 << 48) | (RAM_BASE + 0x8000);
    type Jit = Tier1JitEngine<Arm64VcpuPlatform>;
    type Vm = Interpreter<Arm64VcpuPlatform>;

    pub(crate) fn setup(
        user: &[u32],
        kernel: &[u32],
    ) -> Result<(Arm64Machine, CpuState), VmmError> {
        let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20))?;
        let pa = |i: u64| RAM_BASE + i * 4096;
        for i in [0, 4, 8] {
            for (a, v) in [
                (pa(i), pa(i + 1) | 3),
                (pa(i + 1), pa(i + 2) | 3),
                (pa(i + 2) + 32, pa(7) | 0xfc3),
                (pa(i + 2), pa(3) | 0x703),
                (pa(i + 2) + 40, pa(11) | 0xf43),
            ] {
                m.memory().write_gpa(Gpa(a), &v.to_le_bytes())?;
            }
        }
        for (a, words) in [(pa(7), user), (pa(3) + 0x400, kernel)] {
            let bytes: Vec<_> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
            m.memory().write_gpa(Gpa(a), &bytes)?;
        }
        let mut s = CpuState::default();
        (s.pc, s.sp_el0, s.sp_el1, s.dit, s.ssbs) = (U, 0x9000, 0xa000, true, true);
        (s.pstate.el, s.pstate.spsel, s.pstate.daif, s.pstate.nzcv) = (0, false, 1, 9);
        (s.sys.sctlr_el1, s.sys.cpacr_el1) = (1 | 8, 1 << 20);
        s.sys.tcr_el1 = (2 << 32) | (2 << 30) | (25 << 16) | 25;
        (s.sys.ttbr1_el1, s.sys.ttbr0_el1) = (pa(0), T1);
        (s.sys.mair_el1, s.sys.vbar_el1) = (0xff, K);
        Ok((m, s))
    }

    pub(crate) fn pair(
        m: &Arm64Machine,
        s: CpuState,
        policy: PauthPolicy,
    ) -> Result<(Jit, Vm), VmmError> {
        let mut cfg = m.config().exec_config;
        cfg.pauth_policy = policy;
        let mut j = Jit::new(cfg, m.vcpu_platform(0)?, 0)?;
        let mut v = Vm::new(cfg, TranslationMode::SoftTlb, m.vcpu_platform(0)?, 0)?;
        j.replace_state(s.clone())?;
        v.replace_state(s)?;
        Ok((j, v))
    }
    pub(crate) fn check(j: &mut Jit, v: &mut Vm, n: u64) -> Result<u64, VmmError> {
        let before = j.stats().slow_steps;
        assert_eq!(j.run(n)?, v.run(n)?);
        assert_eq!(j.state(), v.state());
        assert_eq!(j.vm.stats().exceptions, v.stats().exceptions);
        assert!(j.jit_ctx.fast_traps.is_null());
        Ok(j.stats().slow_steps - before)
    }

    #[test]
    fn pinned_stack_switches_and_x0_survive_cold_and_warm_traps() -> Result<(), VmmError> {
        // Increment both active stacks separately. EL1h also updates the
        // inactive user stack through MRS/MSR SP_EL0 using X0.
        let user = [0x9100_43ff, 0x9100_0400, SVC, 0x17ff_fffd];
        let kernel = [
            0x9100_43ff,
            0x9100_0401,
            0xd538_4100,
            0x9100_4000,
            0xd518_4100,
            ERET,
        ];
        let (m, s) = setup(&user, &kernel)?;
        let (mut j, mut v) = pair(&m, s, PauthPolicy::FullQarma5)?;
        assert!(check(&mut j, &mut v, 20)? > 0);
        assert_eq!(check(&mut j, &mut v, 500)?, 0);
        assert_eq!(
            (j.state().sp_el0, j.state().sp_el1),
            (0x9000 + 52 * 32, 0xa000 + 52 * 16)
        );
        assert_eq!(j.state().x[0], j.state().sp_el0);
        Ok(())
    }

    #[test]
    fn spsel_before_eret_between_el1_stacks() -> Result<(), VmmError> {
        for (select, saved) in [(EL1T, 0x3c5), (EL1H, 0x3c4)] {
            let (m, mut s) = setup(&[], &[ADD_SP, select, ADD_SP, ERET])?;
            s.pc = K + 0x400;
            s.pstate = Pstate::restore(saved).unwrap();
            (s.sys.elr_el1, s.sys.spsr_el1) = (s.pc, saved);
            let (mut j, mut v) = pair(&m, s, PauthPolicy::FullQarma5)?;
            check(&mut j, &mut v, 8)?;
            assert_eq!(check(&mut j, &mut v, 120)?, 0);
            let s = j.state();
            assert_eq!((s.sp_el0, s.sp_el1), (0x9200, 0xa200));
            assert_eq!(s.pstate.spsel, saved & 1 != 0);
        }
        Ok(())
    }

    #[test]
    fn svc_spsel_eret_preserves_el0_and_el1_stacks() -> Result<(), VmmError> {
        let (m, s) = setup(&[SVC, 0x17ff_ffff], &[ADD_SP, EL1T, ADD_SP, ERET])?;
        let (mut j, mut v) = pair(&m, s, PauthPolicy::FullQarma5)?;
        check(&mut j, &mut v, 12)?;
        assert_eq!(check(&mut j, &mut v, 180)?, 0);
        let s = j.state();
        assert_eq!((s.sp_el0, s.sp_el1), (0x9200, 0xa200));
        assert_eq!((s.pstate.el, s.pstate.spsel), (0, false));
        Ok(())
    }

    #[test]
    fn spsel_survives_pan_and_ttbr0_transitions() -> Result<(), VmmError> {
        let code = [
            EL1T,
            ADD_SP,
            0xd518_2001,
            ADD_SP,
            PAN1,
            ADD_SP,
            EL1H,
            ADD_SP,
            0xd518_2002,
            ADD_SP,
            PAN0,
            ADD_SP,
            0x17ff_fff4,
        ];
        let (m, mut s) = setup(&[], &code)?;
        (s.pc, s.pstate, s.x[1], s.x[2]) = (K + 0x400, Pstate::default(), T2, T1);
        let (mut j, mut v) = pair(&m, s, PauthPolicy::FullQarma5)?;
        assert!(check(&mut j, &mut v, 26)? > 0);
        assert_eq!(check(&mut j, &mut v, 130)?, 0);
        assert_eq!((j.state().sp_el0, j.state().sp_el1), (0x9240, 0xa240));
        Ok(())
    }

    #[test]
    fn warm_asids_pan_and_cold_fallback() -> Result<(), VmmError> {
        let (m, mut s) = setup(
            &[],
            &[0xd518_2001, PAN1, 0xd518_4263, 0xd518_2002, 0x17ff_fffc],
        )?;
        s.pc = K + 0x400;
        s.pstate = Pstate::default();
        (s.x[1], s.x[2]) = (T2, T1);
        let (mut j, mut v) = pair(&m, s.clone(), PauthPolicy::FullQarma5)?;
        assert!(check(&mut j, &mut v, 10)? >= 2);
        assert_eq!(check(&mut j, &mut v, 500)?, 0);
        let before = j.state().clone();
        assert!(j.run_one_block_checking_xmm(1).is_err());
        assert!(j.jit_ctx.fast_traps.is_null());
        assert_eq!(j.state(), &before);
        let reused = (1 << 48) | (T2 & 0xffff_ffff_ffff);
        (j.vm.native_entry().cpu.x[1], v.native_entry().cpu.x[1]) = (reused, reused);
        assert_eq!(check(&mut j, &mut v, 1)?, 1);
        s.sys.tcr_el1 |= 1 << 22;
        let (mut j, mut v) = pair(&m, s, PauthPolicy::FullQarma5)?;
        assert_eq!(check(&mut j, &mut v, 1)?, 1);
        Ok(())
    }

    #[test]
    fn warm_ttbr_switch_must_not_execute_old_lower_mapping() -> Result<(), VmmError> {
        // Start in ASID 2, branch to TTBR1, select 1, return to lower VA 0.
        // The switch back to 2 at VA 0 remaps its own successor at VA 4.
        let (m, mut s) = setup(&[], &[0xd518_2002, 0xd61f_0080])?;
        for (table, page, words) in [
            (6, 12, [0xd518_2001u32, 0xd280_0029]),
            (10, 13, [0xd61f_00c0, 0xd280_0049]),
        ] {
            let pa = RAM_BASE + 4096 * page;
            m.memory()
                .write_gpa(Gpa(RAM_BASE + 4096 * table), &(pa | 0xf03).to_le_bytes())?;
            m.memory()
                .write_gpa(Gpa(pa), words.map(u32::to_le_bytes).as_flattened())?;
        }
        (s.pstate, s.pc, s.sys.ttbr0_el1) = (Pstate::default(), 0, T2);
        (s.x[1], s.x[2], s.x[6]) = (T2, T1, K + 0x400);
        let (mut j, mut v) = pair(&m, s, PauthPolicy::FullQarma5)?;
        check(&mut j, &mut v, 3)?;
        assert_eq!(check(&mut j, &mut v, 2)?, 1);
        assert_eq!(j.state().x[9], 2);
        Ok(())
    }

    #[test]
    fn nonglobal_ttbr1_switch_refetches_after_aside1() -> Result<(), VmmError> {
        // Warm ASID 2 then 1 on the same nG kernel page. Only ASID 2
        // sees the remap when the MSR at +0x408 switches back to it.
        let code = [0xd518_2002, 0xd503_201f, 0xd518_2001, 0xd280_0029];
        let (m, mut s) = setup(&[], &code)?;
        let map = |pa: u64| {
            m.memory()
                .write_gpa(Gpa(RAM_BASE + 0x2000), &(pa | 0xf03).to_le_bytes())
        };
        map(RAM_BASE + 0x3000)?;
        (s.pstate, s.pc, s.sys.ttbr0_el1) = (Pstate::default(), K + 0x400, T2);
        (s.x[1], s.x[2]) = (T2, T1);
        let (mut j, mut v) = pair(&m, s, PauthPolicy::FullQarma5)?;
        check(&mut j, &mut v, 2)?;
        m.memory()
            .write_gpa(Gpa(RAM_BASE + 0xc40c), &0xd280_0049u32.to_le_bytes())?;
        map(RAM_BASE + 0xc000)?;
        m.tlbi_broadcast_hub()
            .broadcast_tlbi(fyrun_arm64::Invalidate::Asid, T2);
        assert_eq!(check(&mut j, &mut v, 2)?, 1);
        assert_eq!(j.state().x[9], 2);
        Ok(())
    }

    #[test]
    fn syscall_and_signed_returns_chain_and_trace() -> Result<(), VmmError> {
        for policy in [PauthPolicy::FullQarma5, PauthPolicy::ImpdefFast] {
            for op in [ERET, AA, AB] {
                // SUBS, SVC, B back. PAN off, write signed ELR, ERET[A/B].
                let (m, mut s) = setup(&[0xf100_0400, SVC, 0x17ff_fffe], &[PAN0, 0xd518_4025, op])?;
                s.sys.sctlr_el1 |= 3 << 30;
                s.uao = true;
                s.x[0] = 100;
                s.x[5] = if op == ERET {
                    U + 8
                } else {
                    s.pauth_value(policy, u8::from(op == AB), U + 8, s.sp_el1)
                };
                let (mut j, mut v) = pair(&m, s, policy)?;
                check(&mut j, &mut v, 24)?;
                assert_eq!(check(&mut j, &mut v, 600)?, 0);
                assert_eq!(j.state().sys.esr_el1, 0x5600_0000);
                assert_eq!(v.stats().tlb_invalidations, 0, "interpreter {op:#x}");
                assert_eq!(
                    j.execution_stats().tlb_invalidations,
                    0,
                    "fast trap {op:#x}"
                );
                let trace = Arc::new(El0Trace::new(32)?);
                j.set_el0_trace(Some(trace.clone()));
                assert!(check(&mut j, &mut v, 24)? >= 8);
                let summary = trace.snapshot().0;
                assert_eq!((summary.svc_total, summary.eret_el0_total), (4, 4));
            }
        }
        Ok(())
    }

    #[test]
    fn bad_authentication_retries_before_fetch_fault() -> Result<(), VmmError> {
        let (m, mut s) = setup(&[SVC, 0x17ff_ffff], &[0xd518_4025, AA])?;
        let policy = PauthPolicy::FullQarma5;
        s.sys.sctlr_el1 |= 1 << 31;
        s.x[5] = s.pauth_value(policy, 0, U + 4, s.sp_el1);
        let (mut j, mut v) = pair(&m, s, policy)?;
        check(&mut j, &mut v, 16)?;
        assert_eq!(check(&mut j, &mut v, 16)?, 0);
        j.vm.native_entry().cpu.x[5] ^= 1 << 48;
        v.native_entry().cpu.x[5] ^= 1 << 48;
        assert_eq!(check(&mut j, &mut v, 3)?, 1);
        check(&mut j, &mut v, 1)?;
        assert_eq!(j.state().sys.esr_el1 >> 26, 0x20);
        Ok(())
    }

    #[test]
    fn eret_clears_reservation_and_unmasks_pending_irq() -> Result<(), VmmError> {
        use fyrun_machine_arm64::gic::sysreg::{ICC_IGRPEN1_EL1, ICC_PMR_EL1};
        use fyrun_machine_arm64::platform::{GICD_BASE, GICR_BASE};
        let (mut m, mut s) = setup(&[SVC, 0xc807_7c85, 0x17ff_fffe], &[ERET])?;
        s.x[4] = 0x5000;
        let (mut j, mut v) = pair(&m, s, PauthPolicy::FullQarma5)?;
        check(&mut j, &mut v, 17)?;
        m.monitor()
            .record_with::<VmmError>(0, RAM_BASE + 11 * 4096, 8, || Ok(0))??;
        let before = j.stats().slow_steps;
        j.run(1)?;
        assert_eq!((j.stats().slow_steps, j.jit_ctx.irq_enabled), (before, 1));
        j.run(1)?;
        assert_eq!(j.state().x[7], 1);
        j.run(2)?;
        assert_eq!(j.state().pc, K + 0x400);
        m.write_u32(GICD_BASE, 3)?;
        m.write_u32(GICR_BASE + 0x14, 0)?;
        m.write_u32(GICR_BASE + 0x1_0100, 1 << 30)?;
        m.gic().sysreg_write(0, ICC_PMR_EL1, 0xff)?;
        m.gic().sysreg_write(0, ICC_IGRPEN1_EL1, 1)?;
        m.write_u32(GICR_BASE + 0x1_0200, 1 << 30)?;
        let slow = j.stats().slow_steps;
        j.run(2)?;
        assert_eq!(
            (j.stats().slow_steps, j.state().pc, j.state().sys.elr_el1),
            (slow + 1, K + 0x480, U + 4)
        );
        Ok(())
    }

    #[test]
    fn svc_mrs_esr_pauth_sp_el0_eret_loop_zero_slow_steps() -> Result<(), VmmError> {
        let k = [
            0xd538_5200,
            0xd538_4021,
            0xd538_4002,
            0xd538_4103,
            0xdac1_03e1,
            0xdac1_13e1,
            0x9100_4063,
            0xd518_4103,
            0xd518_4002,
            0xd518_4021,
            ERET,
        ];
        let (m, mut s) = setup(&[0xd400_0021, 0x17ff_ffff], &k)?;
        s.sys.sctlr_el1 |= 1 << 31;
        s.keys.ia = 0x0123_4567_89ab_cdef_fedc_ba98_7654_3210;
        let (mut j, mut v) = pair(&m, s, PauthPolicy::FullQarma5)?;
        check(&mut j, &mut v, 26)?;
        assert_eq!(check(&mut j, &mut v, 260)?, 0);
        assert_eq!(
            (j.state().sys.esr_el1, j.state().sp_el0),
            (0x5600_0001, 0x9000 + 22 * 16)
        );
        Ok(())
    }
}
