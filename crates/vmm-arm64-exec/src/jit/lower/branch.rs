use super::sys::SysMode;
use crate::jit::abi::{CTX, IBTC, IBTC_MULT, IBTC_SHIFT, IbtcEntry, ibtc_slot};
use crate::jit::compile::Block;
use crate::jit::emit::x64::{Alu, Cc, Reg::*, Shift};
use crate::{Branch, Instruction, IsaExt, MemExt};
use std::mem::offset_of;
use vmm_contracts::VmmError;

pub(in crate::jit) fn supports_trap(op: Instruction, mode: SysMode, word: u32) -> bool {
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

impl crate::jit::emit::x64::Encoder {
    pub(in crate::jit) fn trap_call(&mut self, pc: u64, word: u32, physical_page: u64) {
        use crate::jit::abi::{ARG, TRAP_FN};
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
    pub(in crate::jit) fn direct(&mut self, target: u64) {
        if target >> self.chain_shift == self.start_pc >> self.chain_shift {
            // Until linked, the edge points at a cold PC-setting stub.
            self.edges.push((self.code.jump(None), target));
            return;
        }
        // Cross-granule direct branch: inline constant-slot IBTC probe.
        self.code.imm(Ax, target);
        self.code.load(R8, CTX, IBTC, 8, false);
        let off = (ibtc_slot(target) * size_of::<IbtcEntry>()) as i32;
        self.probe_ibtc(off);
    }

    // R8 + off identifies the slot. Preserve AX for both shared miss edges.
    fn probe_ibtc(&mut self, off: i32) {
        self.code.alu_mem(
            Alu::Cmp,
            Ax,
            R8,
            off + offset_of!(IbtcEntry, pc) as i32,
            true,
        );
        self.code.ibtc_miss(Cc::NotEqual);
        self.code
            .load(R9, R8, off + offset_of!(IbtcEntry, target) as i32, 8, false);
        self.code.test(R9, R9);
        self.code.ibtc_miss(Cc::Equal);
        self.code.jmp_reg(R9);
    }

    pub(in crate::jit) fn branch(
        &mut self,
        pc: u64,
        kind: Branch,
        offset: u64,
    ) -> Result<(), VmmError> {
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
    pub(in crate::jit) fn indirect(&mut self, link: bool, next: u64) {
        if link {
            self.code.imm(Dx, next);
            self.code.put(30, false, Dx);
        }
        self.code.flush_registers();
        // Inline indirect branch target cache (IBTC) lookup:
        // slot = (((pc >> 2) as u32).wrapping_mul(IBTC_MULT) >> IBTC_SHIFT) as usize.
        self.code.mov(Dx, Ax, true);
        self.code.shift(Shift::Shr, Dx, 2, true);
        self.code.imul_imm32(Dx, Dx, IBTC_MULT as i32);
        self.code.shift(Shift::Shr, Dx, IBTC_SHIFT, false);
        self.code.shift(
            Shift::Shl,
            Dx,
            size_of::<IbtcEntry>().trailing_zeros() as u8,
            false,
        );
        self.code.load(R8, CTX, IBTC, 8, false);
        self.code.alu(Alu::Add, R8, Dx, true);
        self.probe_ibtc(0);
    }
}

#[cfg(test)]
mod tests {
    use crate::jit::{JitPlatform, Ram, Tier1JitEngine};
    use crate::{Arm64Machine, Arm64MachineConfig, Platform, platform::RAM_BASE};
    use vmm_contracts::{BusAccessResult, Gpa, GuestMemory, VmmError};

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
                Ok(id == 0xc201)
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
        m.memory()
            .write_gpa(Gpa(s.pc), &0xd518_402fu32.to_le_bytes())?; // MSR ELR_EL1, X15
        let mut hj = Tier1JitEngine::new(
            m.config().exec_config,
            HookPlat(m.vcpu_platform(0)?, Vec::new()),
            0,
        )?;
        hj.replace_state(s)?;
        assert_eq!(hj.run(1)?.retired, 1);
        assert_eq!(hj.platform().1, vec![(0xc201, 0x1111)]);
        assert_eq!(
            (hj.state().sys.elr_el1, hj.stats().slow_steps),
            (0x1234_5678, 1)
        );
        Ok(())
    }

    #[test]
    fn sysreg_el0_el1t_traps_and_uma_daif_match_interpreter() -> Result<(), VmmError> {
        use crate::{Interpreter, Pstate, TranslationMode};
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
