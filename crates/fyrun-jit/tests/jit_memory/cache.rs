#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]

use crate::common::*;
use crate::common::{Bus, LeaseBus};
use fyrun_arm64::*;
use fyrun_jit::*;
use fyrun_machine_arm64::{Arm64Machine, Arm64SmpRunner, SmpEngineKind};

const ERET: u32 = 0xd69f_03e0;
const SVC: u32 = 0xd400_0001;
const INC: u32 = 0x9100_0400;
const BR9: u32 = 0xd61f_0120;
const TLBI: u32 = 0xd508_871f;
const RET: u32 = 0xd65f_03c0;

fn bl(from: u64, to: u64) -> u32 {
    0x9400_0000 | ((((to.wrapping_sub(from) as i64) >> 2) as u32) & 0x03ff_ffff)
}

fn bne(from: u64, to: u64) -> u32 {
    0x5400_0001 | (((((to.wrapping_sub(from) as i64) >> 2) as u32) & 0x7_ffff) << 5)
}

fn code(b: &mut Bus, at: usize, words: &[u32]) {
    for (i, word) in words.iter().enumerate() {
        let p = at + 4 * i;
        b.ram[p..p + 4].copy_from_slice(&word.to_le_bytes());
    }
}

fn put(b: &mut Bus, p: usize, value: u64) {
    b.ram[p..p + 8].copy_from_slice(&value.to_le_bytes());
}

fn diff(b: Bus, s: CpuState, budgets: &[u64]) -> Tier1JitEngine<LeaseBus> {
    let cfg = default_macos_config();
    let mut jit = Tier1JitEngine::with_arena(cfg, LeaseBus::from_bus(&b), 0, 1 << 20).unwrap();
    let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, b, 0).unwrap();
    jit.replace_state(s.clone()).unwrap();
    vm.replace_state(s).unwrap();
    for &n in budgets {
        assert_eq!(vm.run(n).unwrap(), jit.run(n).unwrap());
        assert_eq!(vm.state(), jit.state());
    }
    assert!(vm.platform().ram == jit.platform().to_bytes());
    jit
}

#[test]
fn svc_roundtrips_keep_warm_blocks() {
    let mut b = Bus::new(0x3000);
    let mut s = CpuState::default();
    (s.pstate.el, s.pstate.spsel, s.sys.vbar_el1) = (0, false, 0x1000);
    code(&mut b, 0, &[SVC, 0x17ff_ffff]);
    code(&mut b, 0x1400, &[INC, ERET]);
    let j = diff(b, s, &[4; 512]);
    assert_eq!((j.state().x[0], j.stats().cache_flushes), (512, 0));
    assert!(j.stats().compiled_blocks <= 4, "{:?}", j.stats());
}

#[test]
fn system_transitions_and_hypercalls() {
    let mut b = Bus::new(0x3000);
    let mut s = CpuState::default();
    s.x[9] = 0;
    // SPSel, PAN, UAO, system reg writes, TLBI, HVC/SMC, and BR X9.
    code(
        &mut b,
        0,
        &[0xd500_40bf, 0xd500_41bf, 0xd500_419f, 0xd500_409f],
    );
    code(
        &mut b,
        16,
        &[0xd500_417f, 0xd500_407f, 0xd518_e100, 0xd518_1040],
    );
    code(
        &mut b,
        32,
        &[0xd518_2020, 0xd518_2040, 0xd518_a200, 0xd518_1000],
    );
    code(&mut b, 48, &[TLBI, 0xd400_0002, 0xd400_0003, BR9]);
    let j = diff(b, s, &[14, 1, 15, 1, 15]);
    assert_eq!((j.state().pc, j.stats().cache_flushes), (56, 0));
    assert!(j.stats().compiled_blocks <= 16);
}

fn mapped(shift: u8) -> (Bus, CpuState) {
    let mut b = Bus::new(0x60000);
    let mut s = CpuState {
        pc: 0x20000,
        ..Default::default()
    };
    s.sys.sctlr_el1 = 1;
    s.sys.tcr_el1 = (2 << 32) | (2 << 30) | (25 << 16) | 25 | if shift == 14 { 2 << 14 } else { 0 };
    s.sys.ttbr0_el1 = (9 << 48) | 0x4000;
    s.sys.mair_el1 = 0xff00;
    s.sys.vbar_el1 = s.pc;
    put(&mut b, 0x4000, 0x8003);
    put(&mut b, 0x8000, 0xc003);
    put(&mut b, 0xc000 + 8 * (0x20000 >> shift), 0x20487);
    (b, s)
}

#[test]
fn el0_indirect_target_switches_asid_and_back() {
    let (mut b, mut s) = mapped(12);
    (s.sys.elr_el1, s.sys.spsr_el1, s.x[9]) = (0x21000, 0, 0x22000);
    (s.x[2], s.x[3], s.x[5]) = ((17 << 48) | 0x10000, s.sys.ttbr0_el1, 0x21000);
    put(&mut b, 0x10000, 0x11003);
    put(&mut b, 0x11000, 0x12003);
    put(&mut b, 0x12100, 0x20487);
    for (table, pa) in [(0xc000, 0x30000), (0x12000, 0x40000)] {
        put(&mut b, table + 0x108, 0x21cc7);
        put(&mut b, table + 0x110, pa | 0xcc7);
    }
    code(&mut b, 0x20000, &[ERET]);
    code(&mut b, 0x21000, &[BR9]);
    code(&mut b, 0x30000, &[INC, SVC]);
    code(&mut b, 0x40000, &[0x9100_0800, SVC]);
    // Switch TTBR0, swap roots, restore ELR to the common indirect branch.
    code(&mut b, 0x20400, &[0xd518_2002, 0xaa02_03e4, 0xaa03_03e2]);
    code(&mut b, 0x2040c, &[0xaa04_03e3, 0xd518_4025, ERET]);
    let j = diff(b, s, &[1, 9, 9, 9, 9]);
    assert_eq!((j.state().x[0], j.stats().cache_flushes), (6, 0));
}

#[test]
fn tlbi_remap_and_revoke_execute() {
    for user in [false, true] {
        let (mut b, mut s) = mapped(12);
        put(&mut b, 0xc100, 0x20487);
        put(&mut b, 0xc108, 0x30000 | 0x4c7);
        put(&mut b, 0xc110, 0xc407); // writable alias of the leaf table
        (s.x[1], s.x[2], s.x[9]) = (0x22108, 0x404c7, 0x21000);
        s.x[3] = 0x404c7 | (1 << if user { 54 } else { 53 });
        (s.sys.elr_el1, s.sys.spsr_el1) = (s.x[9], if user { 0 } else { 5 });
        code(&mut b, 0x20000, &[ERET]);
        for (pa, add) in [(0x30000, INC), (0x40000, 0x9100_0800)] {
            code(&mut b, pa, &[add, SVC]);
        }
        let vec = if user { 0x20400 } else { 0x20200 };
        code(&mut b, vec, &[0xf900_0022, TLBI, 0xaa03_03e2]);
        code(&mut b, vec + 12, &[0xd518_4029, ERET]);
        let j = diff(b, s, &[1, 7, 7, 1]);
        assert_eq!((j.state().x[0], j.stats().cache_flushes), (3, 0));
        assert_eq!(j.state().sys.esr_el1 >> 26, if user { 0x20 } else { 0x21 });
    }
}

#[test]
fn warm_alias_cannot_write_compiled_slice() {
    for shift in [12, 14] {
        for ic in [None, Some(0xd50b_7521), Some(0xd508_751f)] {
            let (mut b, mut s) = mapped(shift);
            for (va, pa) in [(0x24000, 0x30000), (0x28000, 0x30000), (0x2c000, 0x40000)] {
                put(&mut b, 0xc000 + 8 * (va >> shift), pa | 0x407);
            }
            let off = if shift == 14 { 0x3000 } else { 0 };
            (s.x[1], s.x[9], s.x[4], s.x[2]) = (0x24000 + off, 0x28000 + off, 0x2c000, 0x9100_0800);
            code(&mut b, 0x30000 + off as usize, &[INC, RET]);
            // Warm two data mappings. Publishing the BLR target must evict
            // the writable alias but preserve the unrelated second LDR.
            let mut w = vec![0xb940_0023, 0xf940_0085, 0xd63f_0120];
            w.extend([0xf940_0085, 0xb900_0022]);
            w.extend(ic);
            w.push(0xd63f_0120);
            code(&mut b, 0x20000, &w);
            let j = diff(b, s, &[w.len() as u64 + 4]);
            let flushes = 1 + u64::from(ic.is_some());
            assert_eq!(
                (j.state().x[0], j.stats().fast_hits, j.stats().cache_flushes),
                (3, 1, flushes)
            );
        }
    }
}

fn irq_machine() -> Arm64Machine {
    use fyrun_machine_arm64::gic::sysreg::ICC_IGRPEN0_EL1;
    let mut m = build_machine(TEST_RAM_MIB, 1);
    for (a, v) in [
        (GICD_CTLR, 3),
        (GICR0_WAKER, 0),
        (GICR0_IGROUPR0, !(1 << 27)),
        (GICR0_ISENABLER0, (1 << 27) | (1 << 30)),
    ] {
        m.write_u32(a, v).unwrap();
    }
    for (r, v) in [
        (ICC_PMR_EL1, 255),
        (ICC_IGRPEN0_EL1, 1),
        (ICC_IGRPEN1_EL1, 1),
    ] {
        assert!(m.gic().sysreg_write(0, r, v).unwrap());
    }
    for offset in [0x280, 0x300, 0x480, 0x500] {
        write_words(m.memory(), VECTOR_PA + offset, &[INC, ERET]);
    }
    write_words(m.memory(), ENTRY_PA, &[0x1400_0000]);
    m
}

#[test]
fn gic_timer_lines_return_to_both_levels() {
    use fyrun_types::{GicV3InterruptSink, GicV3IrqKind};
    let set_irq = |p: &Arm64Machine, id, lvl| {
        p.gic()
            .set_irq(GicV3IrqKind::Ppi, id, Some(0), lvl)
            .unwrap();
    };
    for el in [0, 1] {
        let m = irq_machine();
        let mut s = m.initial_cpu_state();
        (s.pc, s.x[0], s.sys.vbar_el1) = (ENTRY_PA, 0, VECTOR_PA);
        (s.pstate.el, s.pstate.spsel, s.pstate.daif) = (el, el == 1, 0);
        let cfg = m.config().exec_config;
        let mut j = Tier1JitEngine::with_arena(cfg, m, 0, 1 << 20).unwrap();
        let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, irq_machine(), 0).unwrap();
        j.replace_state(s.clone()).unwrap();
        vm.replace_state(s).unwrap();
        for i in 0..128 {
            let id = if i % 2 == 0 { 27 } else { 30 };
            for p in [vm.platform(), j.platform()] {
                set_irq(p, id, true);
            }
            assert_eq!(vm.run(1).unwrap(), j.run(1).unwrap());
            assert_eq!(vm.state(), j.state());
            let want = VECTOR_PA
                + if el == 0 { 0x400 } else { 0x200 }
                + if id == 27 { 0x100 } else { 0x80 };
            assert_eq!(j.state().pc, want);
            for p in [vm.platform(), j.platform()] {
                set_irq(p, id, false);
            }
            assert_eq!(vm.run(3).unwrap(), j.run(3).unwrap());
            assert_eq!(vm.state(), j.state());
            assert_eq!(j.state().pc, ENTRY_PA);
        }
        assert_eq!(j.state().x[0], 128);
        assert_eq!(j.stats().cache_flushes, 0);
        assert!(j.stats().compiled_blocks <= 4);
    }
}

#[test]
fn watched_indirect_target_after_exception_return() {
    use std::sync::Arc;
    let run = |engine| {
        let m = build_machine(TEST_RAM_MIB, 1);
        let mut s = m.initial_cpu_state();
        (s.pc, s.pstate.el, s.pstate.spsel) = (ENTRY_PA, 0, false);
        (s.sys.vbar_el1, s.x[0], s.x[9]) = (VECTOR_PA, 0, ENTRY_PA + 8);
        write_words(m.memory(), ENTRY_PA, &[BR9, 0, INC, SVC, 0x17ff_fffc]);
        write_words(m.memory(), VECTOR_PA + 0x400, &[ERET]);
        let trace = Arc::new(El0Trace::with_watch_pcs(16, vec![ENTRY_PA + 8]).unwrap());
        let out = Arm64SmpRunner::new(&m, engine)
            .with_el0_trace(Some(trace.clone()))
            .run(s, 320)
            .unwrap();
        let w = trace.pc_snapshot()[0];
        assert_eq!((w.hits, w.last_x0), (64, 63));
        out.vcpus[0].state.clone()
    };
    assert_eq!(run(SmpEngineKind::Interpreter), run(SmpEngineKind::Jit));
}

#[test]
fn counter_access_revoked_at_same_user_pc() {
    fn machine() -> Arm64Machine {
        let m = build_machine(TEST_RAM_MIB, 1);
        write_words(m.memory(), ENTRY_PA, &[0xd53b_e000, SVC]); // MRS CNTFRQ_EL0
        write_words(
            m.memory(),
            VECTOR_PA + 0x400,
            &[0xd518_e11f, 0xd518_4029, ERET],
        );
        m
    }
    let m = machine();
    let mut s = m.initial_cpu_state();
    (s.pc, s.x[9], s.pstate.el, s.pstate.spsel) = (ENTRY_PA, ENTRY_PA, 0, false);
    (s.sys.cntkctl_el1, s.sys.vbar_el1) = (3, VECTOR_PA);
    let cfg = m.config().exec_config;
    let mut j = Tier1JitEngine::with_arena(cfg, m, 0, 1 << 20).unwrap();
    let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, machine(), 0).unwrap();
    j.replace_state(s.clone()).unwrap();
    vm.replace_state(s).unwrap();
    for n in [2, 3, 2] {
        assert_eq!(vm.run(n).unwrap(), j.run(n).unwrap());
        assert_eq!(vm.state(), j.state());
    }
    assert_eq!(
        (j.state().sys.elr_el1, j.state().sys.esr_el1 >> 26),
        (ENTRY_PA, 0x18)
    );
    assert_eq!(j.stats().cache_flushes, 0);
}

#[test]
fn uniprocessor_tlbi_echo_and_external_ic() {
    let m = build_machine(TEST_RAM_MIB, 1);
    let mut s = m.initial_cpu_state();
    s.pc = ENTRY_PA;
    write_words(m.memory(), ENTRY_PA, &[0xd508_831f, 0x17ff_ffff]);
    let mut j = Tier1JitEngine::with_arena(m.config().exec_config, m, 0, 1 << 20).unwrap();
    j.replace_state(s).unwrap();
    assert_eq!(j.run(256).unwrap().retired, 256);
    assert_eq!(j.stats().cache_flushes, 0);
    j.platform().tlbi_broadcast_hub().broadcast_ic(None);
    j.run(2).unwrap();
    assert_eq!(j.stats().cache_flushes, 1);
}

#[test]
fn alignment_change_recompiles_same_load() {
    let (mut b, mut s) = mapped(12);
    put(&mut b, 0xc000, 0x407);
    (s.x[1], s.x[2], s.x[9]) = (1, 3, s.pc); // SCTLR.M | SCTLR.A
    // First load refills the page before the misaligned load, even after MSR.
    code(
        &mut b,
        0x20000,
        &[0xf940_0064, 0xf940_0025, 0xd518_1002, BR9],
    );
    let j = diff(b, s, &[4, 2]);
    assert_eq!(
        (j.state().sys.elr_el1, j.state().sys.esr_el1 & 63),
        (0x20004, 0x21)
    );
    assert_eq!(j.stats().cache_flushes, 0);
}

#[test]
fn both_writable_aliases_lose_fast_store_on_publication() {
    for store in [0xb900_0022, 0xb900_0082] {
        let (mut b, mut s) = mapped(12);
        for va in [0x24000, 0x25000, 0x26000] {
            put(&mut b, 0xc000 + 8 * (va >> 12), 0x30407);
        }
        (s.x[1], s.x[4], s.x[9], s.x[2]) = (0x24000, 0x25000, 0x26000, 0x9100_0800);
        code(&mut b, 0x30000, &[INC, RET]);
        // Confirm both aliases hit before BLR publishes their shared page.
        code(
            &mut b,
            0x20000,
            &[0xb940_0023, 0xb940_0085, 0xb940_0023, 0xb940_0085],
        );
        code(&mut b, 0x20010, &[0xd63f_0120, store, 0xd63f_0120]);
        let j = diff(b, s, &[11]);
        assert_eq!(
            (j.state().x[0], j.stats().fast_hits, j.stats().cache_flushes),
            (3, 2, 1)
        );
    }
}

#[test]
fn split_store_hits_only_second_compiled_page() {
    let (mut b, mut s) = mapped(12);
    // Non-contiguous physical pages. Only the upper half overlaps code.
    put(&mut b, 0xc120, 0x30407);
    put(&mut b, 0xc128, 0x40407);
    (s.x[1], s.x[2], s.x[9]) = (0x24ffc, 0x9100_0800_dead_beef, 0x25000);
    code(&mut b, 0x40000, &[INC, RET]);
    code(&mut b, 0x20000, &[0xd63f_0120, 0xf900_0022, 0xd63f_0120]);
    let j = diff(b, s, &[7]);
    assert_eq!((j.state().x[0], j.stats().cache_flushes), (3, 1));
    let ram = j.platform().to_bytes();
    assert_eq!(&ram[0x30ffc..0x31000], &0xdead_beefu32.to_le_bytes());
}

#[test]
fn cross_page_bl_chain_ibtc_invalidation_and_shared_trampoline_abi() {
    // 1. 16-page BL->RET chain looped 128 times: exact parity + warm cross-page chaining.
    let mut b = Bus::new(0x3_0000);
    let mut caller = Vec::with_capacity(18);
    for i in 0..16u64 {
        let callee = 0x1_0000 + i * 0x1000;
        code(&mut b, callee as usize, &[INC, RET]);
        caller.push(bl(0x1200 + i * 4, callee));
    }
    caller.extend([0xf100_0421, bne(0x1244, 0x1200)]); // SUBS X1,X1,#1; B.NE 0x1200
    code(&mut b, 0x1200, &caller);
    let mut s = CpuState::default();
    (s.pc, s.x[1]) = (0x1200, 128);
    let j = diff(b.clone(), s.clone(), &[128 * 50]);
    assert_eq!((j.state().x[0], j.stats().cache_flushes), (2048, 0));
    assert!(j.stats().chained_transitions > 0, "{:?}", j.stats());
    // Shared trampoline ABI / XMM6..15 probe & undersized arena rejection.
    let cfg = default_macos_config();
    assert!(Tier1JitEngine::with_arena(cfg, LeaseBus::from_bus(&b), 0, 64).is_err());
    let mut jp = Tier1JitEngine::with_arena(cfg, LeaseBus::from_bus(&b), 0, 1 << 20).unwrap();
    jp.replace_state(s).unwrap();
    let (retired, ok) = jp.run_one_block_checking_xmm(4).unwrap();
    assert!(ok && retired >= 1);

    // 2. TTBR0 switch, TLBI remap, and IC IVAU immediately invalidate cross-page BL IBTC.
    let (mut b2, mut s2) = mapped(12);
    for (p, v) in [(0xc108, 0x30c07), (0xc110, 0x0c407), (0x10000, 0x11003)] {
        put(&mut b2, p, v);
    }
    for (p, v) in [(0x11000, 0x12003), (0x12100, 0x20487), (0x12108, 0x40c07)] {
        put(&mut b2, p, v);
    }
    code(&mut b2, 0x30000, &[INC, RET]);
    code(&mut b2, 0x40000, &[0x9100_0c00, RET]);
    code(&mut b2, 0x50000, &[0x9100_1400, RET]);
    (s2.x[2], s2.x[3], s2.x[4]) = ((17 << 48) | 0x10000, s2.sys.ttbr0_el1, 0x50407);
    (s2.x[5], s2.x[6], s2.x[7]) = (0x22108, 0x9100_1c00, 0x21000);
    // BL x2, MSR TTBR0 (X2), BL, MSR TTBR0 (X3), STR remap+TLBI, BL, STR patch+IC IVAU+DSB+ISB, BL.
    let call = |i: u64| bl(0x20000 + 4 * i, 0x21000);
    code(&mut b2, 0x20000, &[call(0), call(1), 0xd518_2002, call(3)]);
    code(&mut b2, 0x20010, &[0xd518_2003, 0xf900_00a4, TLBI, call(7)]);
    code(
        &mut b2,
        0x20020,
        &[0xb900_00e6, 0xd50b_7527, 0xd503_3b9f, 0xd503_3fdf],
    );
    code(&mut b2, 0x20030, &[call(12)]);
    let j2 = diff(b2, s2, &[23]);
    assert_eq!((j2.state().x[0], j2.stats().chained_transitions), (17, 1));
}

#[test]
fn cross_page_256_bl_ret_zero_ibtc_collisions() {
    // Exact cross_page_call geometry: 256 pages at stride 4096 with BL targets at
    // frame[i]+0 and RET targets at frame[i]+12 (STR X30,[SP,#-16]!; ADD; BL; LDR X30,[SP],#16; RET).
    let (pages, base, iters) = (256u64, 0x1_0000u64, 128u64);
    let mut b = Bus::new(0x12_0000);
    for i in 0..pages - 1 {
        let f = base + i * 0x1000;
        let frame = [0xf81f_0ffe, INC, bl(f + 8, f + 0x1000), 0xf841_07fe, RET];
        code(&mut b, f as usize, &frame);
    }
    code(&mut b, (base + (pages - 1) * 0x1000) as usize, &[INC, RET]);
    code(
        &mut b,
        0x1000,
        &[bl(0x1000, base), 0xf100_0421, bne(0x1008, 0x1000)],
    );
    let mut s = CpuState::default();
    (s.pc, s.x[1], s.sp_el1) = (0x1000, iters, 0x11_8000);
    let (per_iter, blocks) = (5 * (pages - 1) + 5, 2 * pages + 1);
    let mut j = diff(b, s, &[2 * per_iter]);
    let (before, rem) = (j.stats().chained_transitions, (iters - 2) * per_iter);
    assert_eq!(j.run(rem).unwrap().retired, rem);
    let (st, c) = (j.state(), j.stats().chained_transitions);
    assert_eq!((st.x[0], st.x[1], st.sp()), (iters * pages, 0, 0x11_8000));
    assert_eq!(
        (j.stats().cache_flushes, c - before),
        (0, (iters - 2) * blocks - 1)
    );
}

#[test]
fn br_u64_max_sentinel_misses_ibtc_without_null_jump() {
    let mut b = Bus::new(0x3000);
    code(&mut b, 0, &[BR9]);
    let mut s = CpuState::default();
    (s.sys.vbar_el1, s.x[9]) = (0x1000, u64::MAX);
    for budgets in [&[1u64, 1][..], &[2][..]] {
        let j = diff(b.clone(), s.clone(), budgets);
        assert_eq!((j.state().pc, j.state().sys.elr_el1), (0x1200, u64::MAX));
        assert_eq!(j.state().sys.esr_el1 >> 26, 0x22);
    }
}

#[test]
fn code_publication_evicts_writable_fast_tlb_in_inactive_asid_bank() {
    let (mut b, mut s) = mapped(12);
    for (p, v) in [(0xc120, 0x30c07), (0x10000, 0x11003), (0x11000, 0x12003)] {
        put(&mut b, p, v);
    }
    for (p, v) in [(0x12100, 0x20487), (0x12120, 0x30c07)] {
        put(&mut b, p, v);
    }
    code(&mut b, 0x30000, &[INC, RET]);
    // ASID 9 warms writable VA 0x24000 -> PA 0x30000, switches to ASID 17, publishes code at
    // PA 0x30000 via BLR, switches back to ASID 9, overwrites VA 0x24000, and calls again.
    let seq = [
        0xb940_0146,
        0xd518_2001,
        0xd63f_0140,
        0xd518_2002,
        0xb900_0143,
        0xd63f_0140,
    ];
    code(&mut b, 0x20000, &seq);
    (s.x[1], s.x[2], s.x[3], s.x[10]) =
        ((17 << 48) | 0x10000, s.sys.ttbr0_el1, 0x9100_1c00, 0x24000);
    let j = diff(b, s, &[10]);
    assert_eq!((j.state().x[0], j.stats().cache_flushes), (8, 1));
}
