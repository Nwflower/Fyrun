use crate::Tier1JitEngine;
use crate::abi::EMPTY_IBTC;
use crate::fast_traps::tests::{check, pair};
use fyrun_arm64::{Interpreter, PauthPolicy::FullQarma5, TranslationMode};
use fyrun_machine_arm64::{Arm64Machine, Arm64MachineConfig, platform::RAM_BASE};
use fyrun_types::{Gpa, GuestMemory, VmmError};

const EL1T: u32 = 0xd500_40bf;
const EL1H: u32 = 0xd500_41bf;
const MRS: u32 = 0xd538_4200; // SPSel
const MSR: u32 = 0xd518_4200;
const READ_SP0: u32 = 0xd538_4100;
const WRITE_SP0: u32 = 0xd518_4100;
const ADD_SP: u32 = 0x9100_43ff; // ADD SP, SP, #16
const LDR: u32 = 0xf940_03e0; // LDR X0, [SP]
const STR: u32 = 0xf900_03e0;

fn machine(code: &[u32], vcpus: u16) -> Result<Arm64Machine, VmmError> {
    let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20).with_vcpus(vcpus))?;
    let bytes: Vec<_> = code.iter().flat_map(|w| w.to_le_bytes()).collect();
    m.memory()
        .write_gpa(Gpa(m.initial_cpu_state().pc), &bytes)?;
    Ok(m)
}

#[test]
fn both_smp_modes_switch_stacks_inside_one_block() -> Result<(), VmmError> {
    let code = [
        LDR | 7, // warm the shared data page before measuring
        EL1T,
        ADD_SP,
        EL1T,
        STR | 1,
        LDR | 3,
        EL1H,
        ADD_SP,
        EL1H,
        STR | 2,
        LDR | 4,
    ];
    for guarded in [false, true] {
        let (m, reference) = (machine(&code, 2)?, machine(&code, 2)?);
        let mut s = m.initial_cpu_state();
        let base = RAM_BASE + 0x8000;
        (s.sp_el0, s.sp_el1) = (base, base + 256);
        (s.x[1], s.x[2]) = (0xfeed_face, 0x1234_5678);
        let cfg = m.config().exec_config;
        let mut j = Tier1JitEngine::new(cfg, m.vcpu_platform(0)?, 0)?;
        let mut v = Interpreter::new(
            cfg,
            TranslationMode::SoftTlb,
            reference.vcpu_platform(0)?,
            0,
        )?;
        j.enable_telemetry();
        j.replace_state(s.clone())?;
        v.replace_state(s)?;
        check(&mut j, &mut v, 1)?;
        if guarded {
            m.monitor()
                .record_with::<VmmError>(1, base + 4096, 8, || Ok(0))?
                .unwrap();
        }
        let before = j.stats().native_entries;
        assert_eq!(check(&mut j, &mut v, 10)?, 0);
        assert_eq!(j.stats().native_entries - before, 1);
        assert_eq!(j.jit_ctx.ibtc == EMPTY_IBTC.as_ptr(), guarded);
        let s = j.state();
        assert_eq!(
            (s.sp_el0, s.sp_el1, s.pstate.spsel),
            (base + 16, base + 272, true)
        );
        assert_eq!(s.x[3..5], s.x[1..3]);
        let (mut actual, mut expected) = ([0; 4096], [0; 4096]);
        m.memory().read_gpa(Gpa(base), &mut actual)?;
        reference.memory().read_gpa(Gpa(base), &mut expected)?;
        assert_eq!(actual, expected);
    }
    Ok(())
}

#[test]
fn sp_el0_access_uses_live_selector_and_traps_at_faulting_pc() -> Result<(), VmmError> {
    for op in [READ_SP0, WRITE_SP0] {
        let m = machine(&[ADD_SP, EL1T, ADD_SP, op], 1)?;
        let mut s = m.initial_cpu_state();
        let pc = s.pc;
        (s.sp_el0, s.sp_el1) = (0x1000, 0x2000);
        let (mut j, mut v) = pair(&m, s, FullQarma5)?;
        assert_eq!(check(&mut j, &mut v, 4)?, 1);
        let s = j.state();
        assert_eq!(
            (s.sys.elr_el1, s.sys.esr_el1 >> 26, s.sys.spsr_el1 & 31),
            (pc + 12, 0, 4)
        );
        assert_eq!((s.sp_el0, s.sp_el1), (0x1010, 0x2010));
    }
    let m = machine(
        &[ADD_SP, EL1H, READ_SP0, WRITE_SP0 | 1, READ_SP0 | 2, ADD_SP],
        1,
    )?;
    let mut s = m.initial_cpu_state();
    s.pstate.spsel = false;
    (s.sp_el0, s.sp_el1, s.x[1]) = (0x1000, 0x2000, 0x3000);
    let (mut j, mut v) = pair(&m, s, FullQarma5)?;
    assert_eq!(check(&mut j, &mut v, 6)?, 0);
    let s = j.state();
    assert_eq!(
        (s.x[0], s.x[2], s.sp_el0, s.sp_el1),
        (0x1010, 0x3000, 0x3000, 0x2010)
    );
    Ok(())
}

#[test]
fn register_form_masks_high_bits_and_handles_xzr() -> Result<(), VmmError> {
    let code = [
        MSR | 1,
        ADD_SP,
        MSR | 1,
        MRS | 3,
        MSR | 2,
        MRS | 4,
        ADD_SP,
        MRS | 31,
        MSR | 31,
        MRS | 5,
    ];
    let m = machine(&code, 1)?;
    let mut s = m.initial_cpu_state();
    (s.x[1], s.x[2], s.x[4]) = (!1, !0, !0);
    (s.sp_el0, s.sp_el1) = (0x1000, 0x2000);
    let (mut j, mut v) = pair(&m, s, FullQarma5)?;
    assert_eq!(check(&mut j, &mut v, code.len() as u64)?, 0);
    let s = j.state();
    assert_eq!(s.x[3..6], [0, 1, 0]);
    assert_eq!(
        (s.sp_el0, s.sp_el1, s.pstate.spsel),
        (0x1010, 0x2010, false)
    );
    Ok(())
}

#[test]
fn el0_traps_on_immediate_and_register_forms() -> Result<(), VmmError> {
    for (op, ec) in [(EL1T, 0), (EL1H, 0), (MRS, 0x18), (MSR, 0x18)] {
        let m = machine(&[op], 1)?;
        let mut s = m.initial_cpu_state();
        (s.pstate.el, s.pstate.spsel, s.x[0]) = (0, false, 1);
        let (mut j, mut v) = pair(&m, s, FullQarma5)?;
        assert_eq!(check(&mut j, &mut v, 1)?, 1);
        assert_eq!(j.state().sys.esr_el1 >> 26, ec);
    }
    Ok(())
}

#[test]
fn switches_preserve_nzcv_and_discard_sp_alignment() -> Result<(), VmmError> {
    for op in [EL1T, MSR | 1] {
        // SUBS X0,X0,#1; switch; B.EQ +8
        let m = machine(&[0xf100_0400, op, 0x5400_0040], 1)?;
        let mut s = m.initial_cpu_state();
        let pc = s.pc;
        (s.x[0], s.x[1]) = (1, 0);
        let (mut j, mut v) = pair(&m, s, FullQarma5)?;
        assert_eq!(check(&mut j, &mut v, 3)?, 0);
        assert_eq!((j.state().pc, j.state().pstate.nzcv), (pc + 16, 6));

        // Both stacks share a hot translation. Only the first is aligned.
        let m = machine(&[LDR, LDR, op, LDR], 1)?;
        let mut s = m.initial_cpu_state();
        let pc = s.pc;
        (s.sp_el1, s.sp_el0, s.x[1]) = (RAM_BASE + 0x8000, RAM_BASE + 0x8008, 0);
        s.sys.sctlr_el1 = 8;
        let (mut j, mut v) = pair(&m, s, FullQarma5)?;
        check(&mut j, &mut v, 1)?;
        assert_eq!(check(&mut j, &mut v, 3)?, 1);
        let sys = &j.state().sys;
        assert_eq!((sys.esr_el1 >> 26, sys.elr_el1), (0x26, pc + 12));
    }
    Ok(())
}

#[test]
fn pauth_uses_switched_sp_as_modifier() -> Result<(), VmmError> {
    for (pac, aut) in [(0xd503_233f, 0xd503_23bf), (0xd503_237f, 0xd503_23ff)] {
        // Keep a copy of the signed LR, then switch away and back before AUT.
        let code = [EL1T, ADD_SP, pac, 0xaa1e_03e1, EL1H, ADD_SP, EL1T, aut];
        let m = machine(&code, 1)?;
        let mut s = m.initial_cpu_state();
        (s.sp_el0, s.sp_el1, s.x[30]) = (0x1000, 0x2000, 0x1234);
        s.sys.sctlr_el1 |= 3 << 30;
        s.sys.tcr_el1 = 25 | (25 << 16);
        let (mut j, mut v) = pair(&m, s, FullQarma5)?;
        assert_eq!(check(&mut j, &mut v, code.len() as u64)?, 0);
        assert_ne!(j.state().x[1], 0x1234);
        assert_eq!(j.state().x[30], 0x1234);
    }
    Ok(())
}

#[test]
fn variable_prefix_commits_each_bank_before_budget_exit() -> Result<(), VmmError> {
    let m = machine(&[ADD_SP, EL1T, ADD_SP, EL1H, ADD_SP, EL1T], 1)?;
    let mut s = m.initial_cpu_state();
    let pc = s.pc;
    (s.sp_el0, s.sp_el1) = (0x1000, 0x2000);
    let (mut j, mut v) = pair(&m, s, FullQarma5)?;
    // The second distinct truncation creates a reusable variable prefix.
    for budget in [1, 2, 3, 4, 5, 6, 1] {
        j.vm.native_entry().cpu.pc = pc;
        v.native_entry().cpu.pc = pc;
        assert_eq!(check(&mut j, &mut v, budget)?, 0);
        assert_eq!(j.state().pc, pc + 4 * budget);
    }
    assert_eq!(j.stats().compiled_blocks, 2);
    Ok(())
}

#[test]
fn toggles_reuse_both_ibtc_targets_across_dispatch() -> Result<(), VmmError> {
    // Each run ends in the opposite mode. The following dispatch must
    // retain the previous entry as well as the new branch destination.
    let m = machine(&[EL1T, 0xd61f_0020, EL1H, 0xd61f_0040], 1)?;
    let mut s = m.initial_cpu_state();
    let pc = s.pc;
    (s.x[1], s.x[2]) = (pc + 8, pc);
    let (mut j, mut v) = pair(&m, s, FullQarma5)?;
    assert_eq!(check(&mut j, &mut v, 128)?, 0);
    let targets = [pc, pc + 8].map(|addr| {
        let entry = j.fast.active_ibtc().iter().find(|e| e.pc == addr).unwrap();
        (addr, entry.target)
    });
    let compiled = j.stats().compiled_blocks;
    for _ in 0..8 {
        let old = j.state().pstate.spsel;
        assert_eq!(check(&mut j, &mut v, 66)?, 0);
        assert_ne!(j.state().pstate.spsel, old);
        for (addr, target) in targets {
            assert!(j.fast.active_ibtc_matches(addr, target));
        }
        assert_eq!(j.stats().compiled_blocks, compiled);
    }
    Ok(())
}
