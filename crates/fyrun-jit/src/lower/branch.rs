use super::sys::SysMode;
use crate::abi::{CTX, IBTC, IBTC_MULT, IBTC_SET_SHIFT, IBTC_WAYS, IbtcEntry, ibtc_set};
use crate::compile::Block;
use crate::emit::x64::{Alu, Cc, Reg::*, Shift};
use fyrun_arm64::{Branch, Instruction, IsaExt, MemExt};
use fyrun_types::VmmError;
use std::mem::offset_of;

const SET_BYTES: usize = IBTC_WAYS * size_of::<IbtcEntry>();

pub(crate) fn supports_trap(op: Instruction, mode: SysMode, word: u32) -> bool {
    if mode.user {
        return matches!(op, Instruction::Svc(_));
    }
    matches!(
        op,
        Instruction::Eret
            | Instruction::MemExt(MemExt::IsaExt(IsaExt::EretAuth { .. }))
            | Instruction::System {
                read: false,
                register: 0xc100 | 0xc213,
                ..
            }
    ) || matches!(word, 0xd500_409f | 0xd500_419f)
}

impl crate::emit::x64::Encoder {
    pub(crate) fn trap_call(&mut self, pc: u64, word: u32, physical_page: u64) {
        use crate::abi::{ARG, TRAP_FN};
        self.flush_registers();
        self.commit_staged_flags();
        self.materialize();
        self.store_pins();
        self.push(CTX); // RSP is now 16-byte aligned
        #[cfg(windows)]
        {
            self.immediate(Alu::Sub, Sp, 32);
            self.imm(Dx, word.into());
            self.imm(R8, pc);
            self.imm(R9, physical_page);
        }
        #[cfg(not(windows))]
        {
            self.imm(Si, word.into());
            self.imm(Dx, pc);
            self.imm(Cx, physical_page);
        }
        self.mov(ARG, CTX, true);
        self.load(Ax, CTX, TRAP_FN, 8, false);
        self.call(Ax);
        #[cfg(windows)]
        self.immediate(Alu::Add, Sp, 32);
        self.pop(CTX);
        self.load_pins();
        self.test(Ax, Ax);
        self.slow_exit(Some(Cc::Equal), pc, word);
    }
}

impl Block {
    pub(crate) fn direct(&mut self, target: u64) {
        if target >> self.chain_shift == self.start_pc >> self.chain_shift {
            // Until linked, the edge points at a cold PC-setting stub.
            self.edges.push((self.code.jump(None), target));
            return;
        }
        // Cross-granule direct branch: inline constant-set IBTC probe.
        self.code.imm(Ax, target);
        self.code.load(R8, CTX, IBTC, 8, false);
        let off = (ibtc_set(target) * SET_BYTES) as i32;
        self.probe_ibtc(off);
    }

    // R8 + off identifies Way 0. All three miss edges pass the guest PC in AX.
    fn probe_ibtc(&mut self, off: i32) {
        let pc = off + offset_of!(IbtcEntry, pc) as i32;
        self.code.alu_mem(Alu::Cmp, Ax, R8, pc, true);
        self.code.bytes.extend([0x70 + Cc::NotEqual as u8, 0]); // JNE rel8 to Way 1
        let start = self.code.label();
        self.jump_ibtc_target(off);
        // Skip only MOV (at most 7 bytes), TEST, JE rel32 and JMP R9.
        let distance = self.code.label() - start;
        assert!(i8::try_from(distance).is_ok());
        self.code.bytes[start - 1] = distance as u8;

        let stride = size_of::<IbtcEntry>() as i32;
        self.code.alu_mem(Alu::Cmp, Ax, R8, pc + stride, true);
        self.code.ibtc_miss(Cc::NotEqual);
        self.jump_ibtc_target(off + stride);
    }

    fn jump_ibtc_target(&mut self, off: i32) {
        self.code
            .load(R9, R8, off + offset_of!(IbtcEntry, target) as i32, 8, false);
        self.code.test(R9, R9);
        self.code.ibtc_miss(Cc::Equal);
        self.code.jmp_reg(R9);
    }

    pub(crate) fn branch(&mut self, pc: u64, kind: Branch, offset: u64) -> Result<(), VmmError> {
        let next = pc.wrapping_add(4);
        let taken = pc.wrapping_add(offset);
        let condition = match kind {
            Branch::Register { link, rn } => {
                self.code.retire();
                self.code.get(Ax, rn, false);
                self.indirect(link, next);
                return Ok(());
            }
            Branch::Direct { link } => {
                self.code.retire();
                if link {
                    self.code.imm(Dx, next);
                    self.code.put(30, false, Dx);
                }
                self.code.flush_registers();
                self.direct(taken);
                return Ok(());
            }
            Branch::Condition(cond) => self.code.condition(cond),
            Branch::Test { rt, mask, nonzero } => {
                if rt != 31 && (mask == u64::MAX || mask == u64::from(u32::MAX)) {
                    let reg = self.code.allocate(rt, false);
                    self.code.test_zero(reg, mask == u64::MAX);
                } else {
                    self.code.get(Ax, rt, false);
                    self.code.imm(Dx, mask);
                    self.code.test(Ax, Dx);
                }
                if nonzero { Cc::NotEqual } else { Cc::Equal }
            }
        };
        // MOV-only writeback preserves the condition on both arms.
        self.code.flush_registers();
        let jump = self.code.jump(Some(condition));
        self.code.retire();
        self.direct(next);
        self.code.patch(jump, self.code.label())?;
        self.code.retire();
        self.direct(taken);
        Ok(())
    }

    // AX already holds the target, including any authentication failure bits.
    pub(crate) fn indirect(&mut self, link: bool, next: u64) {
        if link {
            self.code.imm(Dx, next);
            self.code.put(30, false, Dx);
        }
        self.code.flush_registers();
        // Mirror ibtc_set in DX, then scale to the byte offset of Way 0.
        self.code.mov(Dx, Ax, true);
        self.code.shift(Shift::Shr, Dx, 2, true);
        self.code.imul_imm32(Dx, Dx, IBTC_MULT as i32);
        self.code.shift(Shift::Shr, Dx, IBTC_SET_SHIFT, false);
        self.code
            .shift(Shift::Shl, Dx, SET_BYTES.trailing_zeros() as u8, false);
        self.code.load(R8, CTX, IBTC, 8, false);
        self.code.alu(Alu::Add, R8, Dx, true);
        self.probe_ibtc(0);
    }
}

#[cfg(test)]
mod tests {
    use crate::abi::{IBTC_MULT, ibtc_set};
    use crate::{JitPlatform, Ram, Tier1JitEngine};
    use fyrun_arm64::Platform;
    use fyrun_machine_arm64::{Arm64Machine, Arm64MachineConfig, platform::RAM_BASE};
    use fyrun_types::{BusAccessResult, Gpa, GuestMemory, VmmError};

    #[test]
    fn colliding_branches_chain_in_both_ways_in_both_smp_store_modes() -> Result<(), VmmError> {
        // These PCs collide even with the previous 12-bit direct-mapped hash.
        let (a, b) = (RAM_BASE, RAM_BASE + 0x4154);
        let old_slot = |pc: u64| ((pc >> 2) as u32).wrapping_mul(IBTC_MULT) >> 20;
        assert_eq!(old_slot(a), old_slot(b));
        assert_eq!(ibtc_set(a), ibtc_set(b));
        let offset = ((b - a) / 4) as u32;
        for [to_b, to_a] in [
            [0xd61f_0120, 0xd61f_0140], // BR X9, BR X10
            [
                0x1400_0000 | offset,
                0x1400_0000 | (offset.wrapping_neg() & 0x03ff_ffff),
            ],
        ] {
            let m = Arm64Machine::new(Arm64MachineConfig::new(a, 4 << 20).with_vcpus(2))?;
            m.memory().write_gpa(Gpa(a), &to_b.to_le_bytes())?;
            m.memory().write_gpa(Gpa(b), &to_a.to_le_bytes())?;
            let mut cpu = m.initial_cpu_state();
            (cpu.pc, cpu.x[9], cpu.x[10]) = (a, b, a);
            let mut jit = Tier1JitEngine::new(m.config().exec_config, m.vcpu_platform(0)?, 0)?;
            jit.enable_telemetry();
            jit.replace_state(cpu)?;
            for guarded in [false, true] {
                if guarded {
                    m.monitor()
                        .record_with::<VmmError>(1, a + 0x8_0000, 8, || Ok(0))??;
                }
                assert_eq!(jit.run(128)?.retired, 128);
                let before = jit.stats();
                // One initial entry and 999 chains leave no room for a miss or slow step.
                assert_eq!(jit.run(1_000)?.retired, 1_000);
                let table = if guarded {
                    jit.fast.guarded_ibtc()
                } else {
                    jit.fast.active_ibtc()
                };
                assert_eq!(jit.jit_ctx.ibtc, table.as_ptr());
                assert_eq!(jit.state().pc, a);
                assert_eq!(jit.stats().native_entries - before.native_entries, 1);
                assert_eq!(
                    jit.stats().smp_guarded_entries - before.smp_guarded_entries,
                    u64::from(guarded)
                );
                assert_eq!(
                    jit.stats().chained_transitions - before.chained_transitions,
                    999
                );
                assert_eq!(jit.stats().slow_steps, before.slow_steps);
            }
            m.monitor().clear_vcpu(1)?;
        }
        Ok(())
    }

    #[test]
    fn custom_platform_sysreg_write_hook_bypasses_inline_core_regs() -> Result<(), VmmError> {
        struct HookPlat<P>(P, Vec<(u16, u64)>);
        impl<P: Platform> Platform for HookPlat<P> {
            fn read(&mut self, g: Gpa, b: &mut [u8]) -> Result<BusAccessResult, VmmError> {
                self.0.read(g, b)
            }
            fn write(&mut self, g: Gpa, b: &[u8]) -> Result<BusAccessResult, VmmError> {
                self.0.write(g, b)
            }
            fn sysreg_write(&mut self, _: u16, id: u16, v: u64) -> Result<bool, VmmError> {
                self.1.push((id, v));
                Ok(matches!(id, 0xc201 | 0xc210))
            }
        }
        impl<P: JitPlatform> JitPlatform for HookPlat<P> {
            fn ram(&self) -> Option<Ram<'_>> {
                self.0.ram()
            }
        }
        let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20))?;
        let mut s = m.initial_cpu_state();
        (s.sys.elr_el1, s.x[15]) = (0x1234_5678, 0x1111);
        // MSR ELR_EL1, X15; MSR SPSel, #0; MSR SPSel, X15.
        // Only register forms pass through the platform hook.
        let code = [0xd518_402fu32, 0xd500_40bf, 0xd518_420f];
        m.memory()
            .write_gpa(Gpa(s.pc), code.map(u32::to_le_bytes).as_flattened())?;
        let mut hj = Tier1JitEngine::new(
            m.config().exec_config,
            HookPlat(m.vcpu_platform(0)?, Vec::new()),
            0,
        )?;
        hj.replace_state(s)?;
        assert_eq!(hj.run(3)?.retired, 3);
        assert_eq!(hj.platform().1, [(0xc201, 0x1111), (0xc210, 0x1111)]);
        assert!(!hj.state().pstate.spsel);
        assert_eq!(
            (hj.state().sys.elr_el1, hj.stats().slow_steps),
            (0x1234_5678, 2)
        );
        Ok(())
    }

    #[test]
    fn sysreg_el0_el1t_traps_and_uma_daif_match_interpreter() -> Result<(), VmmError> {
        use fyrun_arm64::{Interpreter, Pstate, TranslationMode};
        let mrs = |id: u16, rt: u32| 0xd520_0000 | (u32::from(id) << 5) | rt;
        let msr = |id: u16, rt: u32| 0xd500_0000 | (u32::from(id) << 5) | rt;
        let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20))?;
        let (base, cfg) = (m.initial_cpu_state(), m.config().exec_config);
        let mut jit = Tier1JitEngine::new(cfg, m.vcpu_platform(0)?, 0)?;
        let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, m.vcpu_platform(0)?, 0)?;
        for (el, spsel, uma, insn, slow) in [
            (0, false, false, mrs(0xc290, 0), 1u64),
            (0, false, false, mrs(0xc212, 0), 1),
            (0, false, false, mrs(0xc213, 0), 1),
            (0, false, false, mrs(0xda11, 0), 1),
            (0, false, true, mrs(0xda11, 0), 0),
            (1, false, false, mrs(0xc208, 0), 1),
            (1, false, false, msr(0xc208, 0), 1),
            (1, true, false, mrs(0xc208, 0), 0),
            (1, true, false, msr(0xc208, 0), 0),
            (1, true, false, msr(0xc212, 0), 1),
        ] {
            m.memory().write_gpa(Gpa(base.pc), &insn.to_le_bytes())?;
            let mut st = base.clone();
            (st.x[0], st.sp_el0, st.sp_el1) = (0x1010, 0x2020, 0x3030);
            st.sys.vbar_el1 = RAM_BASE + 0x2000;
            st.pstate = Pstate {
                el,
                spsel,
                daif: 0xa,
                nzcv: 0,
            };
            st.sys.sctlr_el1 = if uma { 1 << 9 } else { 0 };
            jit.replace_state(st.clone())?;
            vm.replace_state(st)?;
            let before = jit.stats().slow_steps;
            assert_eq!(jit.run(1)?, vm.run(1)?);
            assert_eq!(
                (jit.state(), jit.stats().slow_steps - before),
                (vm.state(), slow)
            );
        }
        Ok(())
    }
}
