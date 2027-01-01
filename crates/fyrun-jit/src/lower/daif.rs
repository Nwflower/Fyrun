//! DAIF is live across native blocks. Poll only when a write can unmask I or F.
use crate::abi::{CTX, DAIF_BITS, IRQ_ENABLED, IRQ_PENDING, irq_mask};
use crate::emit::x64::{Alu, Encoder, Reg::*, Shift};
use fyrun_types::VmmError;

impl Encoder {
    pub(crate) fn test_pending_irq(&mut self) {
        self.load(R11, CTX, IRQ_PENDING, 8, false);
        self.load(Ax, R11, 0, 4, false);
        self.alu_mem(Alu::And, Ax, CTX, IRQ_ENABLED, false);
    }

    pub(crate) fn daif_immediate(&mut self, pc: u64, set: bool, mask: u8) -> Result<(), VmmError> {
        let bits = i32::from(mask & 15) << 6;
        self.stage_flags();
        self.load(Ax, CTX, DAIF_BITS, 8, false);
        if set {
            self.immediate(Alu::Or, Ax, bits);
            self.store(CTX, DAIF_BITS, Ax, 8);
            if mask & 3 != 0 {
                self.memory_imm32(Alu::And, CTX, IRQ_ENABLED, irq_mask(mask) as i8);
            }
            Ok(())
        } else {
            self.immediate(Alu::And, Ax, !bits);
            self.write_daif(pc, mask & 3 != 0)
        }
    }

    pub(crate) fn daif_register(&mut self, pc: u64, rt: u8) -> Result<bool, VmmError> {
        self.stage_flags();
        self.get(Ax, rt, false);
        self.immediate(Alu::And, Ax, 0x3c0);
        self.write_daif(pc, true)?;
        Ok(true)
    }

    fn write_daif(&mut self, pc: u64, can_unmask: bool) -> Result<(), VmmError> {
        self.store(CTX, DAIF_BITS, Ax, 8);
        // PSTATE.I[7] and F[6] become active-high enables in bits 0 and 1.
        self.mov(Dx, Ax, false);
        self.shift(Shift::Shr, Dx, 7, false);
        self.alu_immediate(Alu::And, Dx, 1, false);
        self.shift(Shift::Shr, Ax, 5, false);
        self.alu_immediate(Alu::And, Ax, 2, false);
        self.alu(Alu::Or, Ax, Dx, false);
        self.alu_immediate(Alu::Xor, Ax, 3, false);
        self.store(CTX, IRQ_ENABLED, Ax, 4);
        if can_unmask {
            // MOV preserves XOR's ZF. Without a flag, redispatch whenever I or F
            // is enabled so the platform can report pending interrupts.
            if self.simd.check_irq {
                self.test_pending_irq();
            }
            self.exit_if_nonzero(pc.wrapping_add(4))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::{IBTC_WAYS, ibtc_slot};
    use crate::fast_traps::tests::{check, pair, setup};
    use crate::{JitPlatform, Ram, Tier1JitEngine};
    use fyrun_arm64::{
        El0Trace, Interpreter, Invalidate, PauthPolicy::FullQarma5, Platform, Pstate,
        TranslationMode,
    };
    use fyrun_machine_arm64::platform::{
        GICD_BASE, GICR_BASE, RAM_BASE, machine::Arm64VcpuPlatform,
    };
    use fyrun_machine_arm64::{Arm64Machine, Arm64MachineConfig};
    use fyrun_types::{BusAccessResult, Gpa, GuestMemory};
    use std::sync::Arc;

    const SET: u32 = 0xd503_40df;
    const CLR: u32 = 0xd503_40ff;
    const MSR: u32 = 0xd51b_4220;
    const MRS: u32 = 0xd53b_4220;
    const SUBS: u32 = 0xf100_0400; // SUBS X0, X0, #1
    const ADD: u32 = 0x9100_0400;
    const RET: u32 = 0xd65f_03c0;
    type Jit = Tier1JitEngine<Arm64VcpuPlatform>;

    fn put(m: &Arm64Machine, pa: u64, words: &[u32]) -> Result<(), VmmError> {
        let bytes: Vec<_> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        m.memory().write_gpa(Gpa(pa), &bytes)
    }

    fn machine(words: &[u32]) -> Result<Arm64Machine, VmmError> {
        let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20))?;
        put(&m, m.initial_cpu_state().pc, words)?;
        Ok(m)
    }

    fn target(j: &Jit, pc: u64) -> Option<u64> {
        let first = ibtc_slot(pc);
        j.fast.active_ibtc()[first..first + IBTC_WAYS]
            .iter()
            .find(|entry| entry.pc == pc)
            .map(|entry| entry.target)
    }

    #[test]
    fn all_daif_masks_preserve_live_flags_and_ignore_res0_and_sp() -> Result<(), VmmError> {
        let m = machine(&[])?;
        for mask in 0..16 {
            let mut s = m.initial_cpu_state();
            s.pstate.daif = 0;
            s.sp_el1 = RAM_BASE + 0x83c0;
            s.x[0] = 1;
            s.x[1] = !0x3c0 | (u64::from(mask) << 6);
            let code = [
                SUBS,
                SET | (mask << 8),
                MRS | 2,
                0x9a81_03e3, // CSEL X3, XZR, X1, EQ
                MSR | 1,
                MRS | 4,
                SUBS,
                CLR | (mask << 8),
                MRS | 5,
                MSR | 31,
                MRS | 6,
            ];
            put(&m, s.pc, &code)?;
            let (mut j, mut v) = pair(&m, s, FullQarma5)?;
            for n in [4, 2, 3, 2] {
                assert_eq!(check(&mut j, &mut v, n)?, 0);
                assert_eq!(j.jit_ctx.irq_enabled, irq_mask(j.state().pstate.daif));
            }
            let bits = u64::from(mask) << 6;
            assert_eq!(j.state().x[2..7], [bits, 0, bits, 0, 0]);
            assert_eq!(j.state().pstate.nzcv, 8);
        }
        Ok(())
    }

    #[test]
    fn el0_uma_controls_immediate_and_register_writes() -> Result<(), VmmError> {
        for word in [SET | 0x200, CLR | 0x100, MSR | 1, MSR | 31] {
            for uma in [false, true] {
                let (m, mut s) = setup(&[word, MRS | 2], &[])?;
                s.sys.sctlr_el1 |= u64::from(uma) << 9;
                s.x[1] = u64::MAX;
                let (mut j, mut v) = pair(&m, s, FullQarma5)?;
                if uma {
                    assert_eq!(check(&mut j, &mut v, 2)?, 0);
                    assert_eq!(j.state().x[2], u64::from(j.state().pstate.daif) << 6);
                } else {
                    assert_eq!(check(&mut j, &mut v, 1)?, 1);
                    assert_eq!(j.state().sys.esr_el1 >> 26, 0x18);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn hook_consumes_only_register_write() -> Result<(), VmmError> {
        struct Hook(Arm64VcpuPlatform, Vec<(u16, u64)>);
        impl Platform for Hook {
            fn read(&mut self, g: Gpa, b: &mut [u8]) -> Result<BusAccessResult, VmmError> {
                self.0.read(g, b)
            }
            fn write(&mut self, g: Gpa, b: &[u8]) -> Result<BusAccessResult, VmmError> {
                self.0.write(g, b)
            }
            fn sysreg_write(&mut self, _: u16, id: u16, value: u64) -> Result<bool, VmmError> {
                self.1.push((id, value));
                Ok(id == 0xda11)
            }
        }
        impl JitPlatform for Hook {
            fn ram(&self) -> Option<Ram<'_>> {
                self.0.ram()
            }
        }
        let m = machine(&[CLR | 0xf00, SET | 0x200, MSR | 1])?;
        let mut s = m.initial_cpu_state();
        s.x[1] = u64::MAX;
        let cfg = m.config().exec_config;
        let hook = || m.vcpu_platform(0).map(|p| Hook(p, vec![]));
        let mut j = Tier1JitEngine::new(cfg, hook()?, 0)?;
        let mut v = Interpreter::new(cfg, TranslationMode::SoftTlb, hook()?, 0)?;
        j.replace_state(s.clone())?;
        v.replace_state(s)?;
        assert_eq!(j.run(3)?, v.run(3)?);
        assert_eq!(j.state(), v.state());
        assert_eq!((j.stats().slow_steps, j.state().pstate.daif), (1, 2));
        assert_eq!(j.platform().1, v.platform().1);
        assert_eq!(j.platform().1, [(0xda11, u64::MAX)]);
        Ok(())
    }

    #[test]
    fn no_irq_flag_delivers_pending_irq_before_add() -> Result<(), VmmError> {
        struct Pending(Arm64VcpuPlatform);
        impl Platform for Pending {
            fn read(&mut self, g: Gpa, b: &mut [u8]) -> Result<BusAccessResult, VmmError> {
                self.0.read(g, b)
            }
            fn write(&mut self, g: Gpa, b: &[u8]) -> Result<BusAccessResult, VmmError> {
                self.0.write(g, b)
            }
            fn pending_irq(&mut self, _: u16) -> Result<Option<u32>, VmmError> {
                Ok(Some(32))
            }
        }
        impl JitPlatform for Pending {
            fn ram(&self) -> Option<Ram<'_>> {
                self.0.ram()
            }
        }
        for word in [CLR | 0x200, MSR | 31] {
            let m = machine(&[word, ADD, 0x1400_0000])?;
            let cfg = m.config().exec_config;
            let mut s = m.initial_cpu_state();
            let (pc, vbar) = (s.pc, RAM_BASE + 0x8000);
            s.sys.vbar_el1 = vbar;
            s.x[0] = 0;
            let platform = || m.vcpu_platform(0).map(Pending);
            let mut j = Tier1JitEngine::new(cfg, platform()?, 0)?;
            let mut v = Interpreter::new(cfg, TranslationMode::SoftTlb, platform()?, 0)?;
            j.replace_state(s.clone())?;
            v.replace_state(s)?;
            assert!(j.platform().irq_flag(0).is_none());
            let out = j.run(2)?;
            assert_eq!(out, v.run(2)?);
            assert_eq!(j.state(), v.state());
            assert_eq!((out.retired, j.state().x[0]), (1, 0));
            assert_eq!(
                (j.state().sys.elr_el1, j.state().pc),
                (pc + 4, vbar + 0x280)
            );
            // Custom buses keep their register-write hook, but DAIFClr is native.
            assert_eq!(j.stats().slow_steps, u64::from(word == (MSR | 31)));
        }
        Ok(())
    }

    #[test]
    fn no_irq_flag_native_msr_exits_only_with_enabled_interrupts() -> Result<(), VmmError> {
        // LeasedRam opts into native core MSRs without providing an IRQ flag.
        for (rt, retired) in [(31, 1), (1, 2)] {
            let m = machine(&[MSR | rt, ADD, 0x1400_0000])?;
            let mut s = m.initial_cpu_state();
            s.x[1] = 0x3c0;
            let ram = crate::LeasedRam::new(m.memory(), Gpa(s.pc), 4096)?;
            let mut j = Tier1JitEngine::new(m.config().exec_config, ram, 0)?;
            j.replace_state(s.clone())?;
            assert_eq!(j.run_one_block_checking_xmm(2)?, (retired, true));
            assert_eq!(j.state().pc, s.pc + 4 * retired);
            assert_eq!(j.state().x[0], s.x[0] + retired - 1);
            assert_eq!(j.jit_ctx.slow, 0);
        }
        Ok(())
    }

    fn pend(m: &mut Arm64Machine, fiq: bool) -> Result<(), VmmError> {
        use fyrun_machine_arm64::gic::sysreg::{ICC_IGRPEN0_EL1, ICC_IGRPEN1_EL1, ICC_PMR_EL1};
        let bit = 1 << 30;
        m.write_u32(GICD_BASE, 3)?;
        m.write_u32(GICR_BASE + 0x14, 0)?;
        if fiq {
            m.write_u32(GICR_BASE + 0x1_0080, !bit)?;
        }
        m.write_u32(GICR_BASE + 0x1_0100, bit)?;
        m.gic().sysreg_write(0, ICC_PMR_EL1, 0xff)?;
        let group = if fiq {
            ICC_IGRPEN0_EL1
        } else {
            ICC_IGRPEN1_EL1
        };
        m.gic().sysreg_write(0, group, 1)?;
        m.write_u32(GICR_BASE + 0x1_0200, bit)
    }

    #[test]
    fn unmask_retires_before_irq_or_fiq_and_never_executes_successor() -> Result<(), VmmError> {
        for (fiq, mask, vector) in [(false, 2, 0x280), (true, 1, 0x300)] {
            for word in [CLR | (mask << 8), MSR | 1, MSR | 31] {
                let mut m = machine(&[SUBS, word, ADD])?;
                let mut s = m.initial_cpu_state();
                let pc = s.pc;
                s.x[0] = 1;
                s.x[1] = !(u64::from(mask) << 6);
                s.sys.vbar_el1 = RAM_BASE + 0x8000;
                pend(&mut m, fiq)?;
                let (mut j, mut v) = pair(&m, s, FullQarma5)?;
                assert_eq!(check(&mut j, &mut v, 3)?, 0);
                assert_eq!(j.stats().native_retired, 2);
                assert_eq!(j.jit_ctx.slow, 0);
                assert_eq!(j.state().pc, RAM_BASE + 0x8000 + vector);
                assert_eq!(j.state().sys.elr_el1, pc + 8);
                assert_eq!(j.state().sys.spsr_el1 >> 28, 6);
                assert_eq!(j.state().x[0], 0);
            }
        }
        Ok(())
    }

    #[test]
    fn svc_saves_inline_daif_and_eret_restores_it() -> Result<(), VmmError> {
        let user = [SET | 0x200, 0xd400_0001, CLR | 0x200, 0x17ff_fffd];
        let (m, mut s) = setup(&user, &[0xd69f_03e0])?;
        s.sys.sctlr_el1 |= 1 << 9;
        let (mut j, mut v) = pair(&m, s, FullQarma5)?;
        check(&mut j, &mut v, 20)?;
        assert_eq!(check(&mut j, &mut v, 103)?, 0);
        assert_eq!((j.state().sys.spsr_el1 >> 6) & 15, 3);
        assert_eq!(j.state().pstate.daif, 3);
        Ok(())
    }

    #[test]
    fn fast_pan_and_ttbr_switches_keep_inline_daif() -> Result<(), VmmError> {
        let code = [
            SET | 0x200,
            0xd518_2001,
            MRS | 3,
            CLR | 0x200,
            0xd500_419f,
            MRS | 4,
            SET | 0x100,
            0xd518_2002,
            MRS | 5,
            CLR | 0x100,
            0xd518_427f,
            MRS | 6,
            0x17ff_fff4,
        ];
        let (m, mut s) = setup(&[], &code)?;
        s.pc = s.sys.vbar_el1 + 0x400;
        s.pstate = Pstate::default();
        s.pstate.daif = 0;
        s.x[1] = (2 << 48) | (RAM_BASE + 0x8000);
        s.x[2] = s.sys.ttbr0_el1;
        let (mut j, mut v) = pair(&m, s, FullQarma5)?;
        check(&mut j, &mut v, 52)?;
        assert_eq!(check(&mut j, &mut v, 260)?, 0);
        assert_eq!(j.state().x[3..7], [128, 0, 64, 0]);
        Ok(())
    }

    #[test]
    fn daif_toggles_keep_both_indirect_targets_across_dispatch() -> Result<(), VmmError> {
        // CLR, BR X1, SET, BR X2. Every run ends with the opposite interrupt mask.
        let m = machine(&[CLR | 0x300, 0xd61f_0020, SET | 0x300, 0xd61f_0040])?;
        let mut s = m.initial_cpu_state();
        let pc = s.pc;
        (s.x[1], s.x[2]) = (pc + 8, pc);
        let (mut j, mut v) = pair(&m, s, FullQarma5)?;
        assert_eq!(check(&mut j, &mut v, 130)?, 0);
        let slots = |j: &Jit| [target(j, pc), target(j, pc + 8)];
        let warm = slots(&j);
        assert!(warm.iter().all(Option::is_some));
        let before = j.stats().compiled_blocks;
        for _ in 0..16 {
            let old = j.state().pstate.daif;
            assert_eq!(check(&mut j, &mut v, 66)?, 0);
            assert_eq!(old ^ j.state().pstate.daif, 3);
            assert_eq!(slots(&j), warm);
            assert_eq!(j.stats().compiled_blocks, before);
        }
        Ok(())
    }

    #[test]
    fn short_calls_never_replace_full_blocks_on_either_side_of_page_boundary()
    -> Result<(), VmmError> {
        for (distance, watch) in [(512, false), (4096, false), (4096, true)] {
            let mut code = [ADD; 65];
            code[63] = 0x9400_0000 | (distance / 4 - 63); // BL leaf
            code[64] = 0xd61f_0140; // BR X10 forces a probe of the loop head
            let (m, reference) = (machine(&code)?, machine(&code)?);
            let mut s = m.initial_cpu_state();
            let (pc, sp) = (s.pc, s.sp_el1);
            let leaf = pc + u64::from(distance);
            s.x[10] = pc;
            s.x[29] = 0x1234_5678;
            for bus in [&m, &reference] {
                // STP X29,X30,[SP,#-16]!; ADD; LDP X29,X30,[SP],#16; RET
                put(bus, leaf, &[0xa9bf_7bfd, ADD, 0xa8c1_7bfd, RET])?;
            }
            let cfg = m.config().exec_config;
            let mut j = Jit::new(cfg, m.vcpu_platform(0)?, 0)?;
            let mut v = Interpreter::new(
                cfg,
                TranslationMode::SoftTlb,
                reference.vcpu_platform(0)?,
                0,
            )?;
            j.replace_state(s.clone())?;
            v.replace_state(s)?;
            let trace = Arc::new(El0Trace::with_watch_pcs(8, vec![leaf + 4])?);
            if watch {
                j.set_el0_trace(Some(trace.clone()));
            }
            let stack = |bus: &Arm64Machine| -> Result<_, VmmError> {
                let mut bytes = [0; 16];
                bus.memory().read_gpa(Gpa(sp - 16), &mut bytes)?;
                Ok(bytes)
            };
            for budget in [1, 2, 63, 64] {
                let before = target(&j, pc);
                check(&mut j, &mut v, budget)?;
                if budget < 64 {
                    assert_eq!(target(&j, pc), before);
                }
                assert_eq!(stack(&m)?, stack(&reference)?);
                check(&mut j, &mut v, 69 * 10 - budget)?;
                assert_eq!(
                    (j.state().pc, j.state().sp(), j.state().x[30]),
                    (pc, sp, pc + 256)
                );
                assert_eq!(stack(&m)?, stack(&reference)?);
                assert!(target(&j, pc).is_some());
            }
            if watch {
                assert_eq!(trace.pc_snapshot()[0].hits, 40);
            }
        }
        Ok(())
    }

    #[test]
    fn targeted_tlbi_refetches_remapped_cross_page_callee_after_short_runs() -> Result<(), VmmError>
    {
        let (m, mut s) = setup(&[0x9400_0400, 0x17ff_ffff], &[])?;
        let leaf = s.pc + 4096;
        s.x[0] = 0;
        let map = |pa: u64, op| {
            put(&m, pa, &[op, RET])?;
            m.memory()
                .write_gpa(Gpa(RAM_BASE + 0x6028), &(pa | 0xfc3).to_le_bytes())
        };
        map(RAM_BASE + 0xb000, ADD)?;
        let (mut j, mut v) = pair(&m, s, FullQarma5)?;
        check(&mut j, &mut v, 1)?;
        check(&mut j, &mut v, 1)?;
        assert_eq!(target(&j, leaf), None);
        check(&mut j, &mut v, 398)?;
        assert_eq!(j.state().x[0], 100);
        let old = target(&j, leaf);
        assert!(old.is_some());
        map(RAM_BASE + 0xc000, 0x9100_0800)?; // ADD X0, X0, #2
        m.tlbi_broadcast_hub()
            .broadcast_tlbi(Invalidate::AllAsidsVa, leaf >> 12);
        check(&mut j, &mut v, 400)?;
        assert_eq!(j.state().x[0], 300);
        assert_ne!(target(&j, leaf), old);
        Ok(())
    }

    #[test]
    fn pending_irq_after_short_call_exits_warm_chain_before_ret() -> Result<(), VmmError> {
        let mut m = machine(&[SET | 0x200, 0x9400_03ff, 0x17ff_fffe])?;
        let s = m.initial_cpu_state();
        let pc = s.pc;
        put(&m, pc + 4096, &[CLR | 0x200, RET])?;
        let (mut j, mut v) = pair(&m, s, FullQarma5)?;
        check(&mut j, &mut v, 200)?;
        let slot = target(&j, pc);
        assert!(slot.is_some());
        check(&mut j, &mut v, 1)?;
        assert_eq!(target(&j, pc), slot);
        pend(&mut m, false)?;
        assert_eq!(check(&mut j, &mut v, 3)?, 0);
        assert_eq!(j.state().sys.elr_el1, pc + 4100);
        assert_eq!(j.state().x[30], pc + 8);
        Ok(())
    }
}
