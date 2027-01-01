use super::*;

const MSR: u32 = 0xd518_1002; // MSR SCTLR_EL1, X2
const LDR: u32 = 0xf940_0020; // LDR X0, [X1]
const LDR_SP: u32 = 0xf940_03e0;
const DATA: u64 = 0x5000;
const LOOP: u64 = K + 0x400;
const BACK: u32 = 0x17ff_ffff;
const PAC: u64 = (3 << 30) | (1 << 27) | (1 << 13);

fn cached(j: &Jit, pc: u64) -> bool {
    j.fast.active_ibtc().iter().any(|entry| entry.pc == pc)
}

// Warm a real IBTC entry and a data translation, then skip the loop
// without replace_state, which would clear both caches.
fn warm(old: u64, value: u64, suffix: &[u32], user: bool) -> Result<(Jit, Vm), VmmError> {
    let (m, mut s) = if user {
        setup(&[&[LDR, BACK, SVC][..], suffix].concat(), &[MSR, ERET])?
    } else {
        setup(&[], &[&[LDR, BACK, MSR][..], suffix].concat())?
    };
    let pc = if user { U } else { LOOP };
    (s.pc, s.pstate.el, s.pstate.spsel) = (pc, u8::from(!user), !user);
    (s.sp_el0, s.sp_el1) = (DATA + 8, DATA + 8);
    (s.x[1], s.x[2], s.x[3], s.x[4]) = (DATA, value, DATA + 1, 0x1234);
    s.sys.sctlr_el1 = old;
    let (mut j, mut v) = pair(&m, s, PauthPolicy::FullQarma5)?;
    check(&mut j, &mut v, 128)?;
    assert!(cached(&j, pc));
    assert_eq!(check(&mut j, &mut v, 64)?, 0);
    j.vm.native_entry().cpu.pc = pc + 8;
    v.native_entry().cpu.pc = pc + 8;
    Ok((j, v))
}

fn assert_warm(j: &Jit, v: &Vm, before: crate::JitStats) {
    assert_eq!(j.stats().fast_misses, before.fast_misses);
    assert_eq!(j.stats().fast_invalidations, before.fast_invalidations);
    assert_eq!(j.execution_stats().tlb_invalidations, 0);
    assert_eq!(v.stats().tlb_invalidations, 0);
}

#[test]
fn dynamic_bits_keep_both_caches_and_update_signing_immediately() -> Result<(), VmmError> {
    let mut code = vec![LDR];
    for op in 0..4 {
        code.extend([
            0xdac1_0024 | (op << 10),
            0xaa04_03e8 + op,
            0xdac1_1024 | (op << 10),
        ]);
    }
    code.extend([0xd518_1003, 0xdac1_0024]); // clear PAC bits, PACIA
    let (mut j, mut v) = warm(1, 1 | PAC | (1 << 23) | (1 << 44), &code, false)?;
    for cpu in [j.vm.native_entry().cpu, v.native_entry().cpu] {
        cpu.x[3] = 1;
    }
    let before = j.stats();
    assert_eq!(check(&mut j, &mut v, 1 + code.len() as u64)?, 2);
    assert_eq!(j.state().x[4], 0x1234);
    assert!(j.state().x[8..12].iter().all(|&x| x != 0x1234));
    assert_warm(&j, &v, before);
    assert!(cached(&j, LOOP));
    Ok(())
}

#[test]
fn alignment_and_el0_controls_refresh_code_but_keep_data_warm() -> Result<(), VmmError> {
    for (bit, op, ec) in [
        (1, 0xf940_0060, 0x25), // LDR X0, [X3] unaligned
        (3, LDR_SP, 0x26),
        (4, LDR_SP, 0x26),
        (9, 0xd53b_4220, 0x18),  // MRS DAIF
        (14, 0xd50b_7421, 0x18), // DC ZVA
    ] {
        let user = bit >= 4;
        let pc = if user { U } else { LOOP };
        let value = if bit >= 9 { 1 } else { 1 | (1 << bit) };
        let (mut j, mut v) = warm(value ^ (1 << bit), value, &[LDR, op], user)?;
        let before = j.stats();
        check(&mut j, &mut v, if user { 4 } else { 2 })?;
        assert!(!cached(&j, pc));
        assert_warm(&j, &v, before);
        check(&mut j, &mut v, 1)?;
        assert_eq!(j.state().sys.esr_el1 >> 26, ec);
        assert_eq!(j.state().sys.elr_el1, pc + 16);
    }
    Ok(())
}

#[test]
fn m_and_wxn_invalidate_translations_and_wxn_denies_next_fetch() -> Result<(), VmmError> {
    for value in [0, 1 | (1 << 19)] {
        let (mut j, mut v) = warm(1, value, &[LDR], false)?;
        let before = j.stats();
        check(&mut j, &mut v, 1)?;
        assert_eq!(j.stats().fast_invalidations, before.fast_invalidations + 1);
        // SoftTLB counts evicted mappings (one code page, one data page).
        assert_eq!(j.execution_stats().tlb_invalidations, 2);
        assert_eq!(v.stats().tlb_invalidations, 2);
        assert!(!cached(&j, LOOP));
        if value != 0 {
            check(&mut j, &mut v, 1)?;
            assert_eq!(j.state().sys.esr_el1 >> 26, 0x21);
            assert_eq!(j.state().sys.esr_el1 & 63, 15);
            assert_eq!(j.state().sys.elr_el1, LOOP + 12);
        }
    }
    Ok(())
}
