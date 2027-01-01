#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]

use crate::common::*;
use fyrun_arm64::*;
use fyrun_jit::Tier1JitEngine;
use fyrun_machine_arm64::platform::machine::Arm64VcpuPlatform;
use fyrun_machine_arm64::{Arm64Machine, GicV3};
use fyrun_types::{Gpa, GuestMemory};

const ADD_ONE: u32 = 0x9100_0400;
const ADD_TWO: u32 = 0x9100_0800;
const BACK: u32 = 0x17ff_ffff;
const DSB_ISH: u32 = 0xd503_3b9f;
const ISB: u32 = 0xd503_3fdf;

fn interpreter(m: &Arm64Machine, id: u16, state: CpuState) -> Interpreter<Arm64VcpuPlatform> {
    let mut vm = Interpreter::new(
        m.config().exec_config,
        TranslationMode::SoftTlb,
        m.vcpu_platform(id).unwrap(),
        id,
    )
    .unwrap();
    vm.replace_state(state).unwrap();
    vm
}

fn reader(m: &Arm64Machine, state: CpuState) -> Tier1JitEngine<Arm64VcpuPlatform> {
    let mut jit = Tier1JitEngine::with_arena(
        m.config().exec_config,
        m.vcpu_platform(0).unwrap(),
        0,
        1 << 20,
    )
    .unwrap();
    jit.replace_state(state).unwrap();
    jit
}

#[test]
fn remote_tlbi_remaps_then_revokes_without_discard() {
    for (tlbi, operand) in [
        (0xd508_831f, 0),                // VMALLE1IS
        (0xd508_8323, 0x21),             // VAE1IS X3
        (0xd508_82a3, (1 << 46) | 0x20), // RVALE1IS X3, last page of a two-page range
    ] {
        for user in [false, true] {
            let m = build_machine(TEST_RAM_MIB, 2);
            let put = |pa, value: u64| m.memory().write_gpa(Gpa(pa), &value.to_le_bytes()).unwrap();
            let leaf = DATA_PA + 0x8108;
            put(DATA_PA, (DATA_PA + 0x4000) | 3);
            put(DATA_PA + 0x4000, (DATA_PA + 0x8000) | 3);
            put(leaf, ENTRY_PA | 0x4c7);
            write_words(m.memory(), ENTRY_PA, &[ADD_ONE, BACK]);
            write_words(m.memory(), VECTOR_PA, &[ADD_TWO, BACK]);
            let mut s = CpuState {
                pc: 0x21000,
                ..Default::default()
            };
            s.sys.sctlr_el1 = 1;
            s.sys.tcr_el1 = (2 << 32) | (2 << 30) | (25 << 16) | 25;
            s.sys.ttbr0_el1 = DATA_PA;
            s.sys.mair_el1 = 0xff00;
            s.pstate.el = u8::from(!user);
            s.pstate.spsel = !user;
            let mut vm = interpreter(&m, 0, s.clone());
            let mut jit = reader(&m, s);
            let mut ap = CpuState {
                pc: SCRATCH_PA,
                ..Default::default()
            };
            ap.x[1] = leaf;
            ap.x[2] = VECTOR_PA | 0x4c7;
            ap.x[3] = operand;
            ap.x[4] = ap.x[2] | (1 << if user { 54 } else { 53 });
            write_words(
                m.memory(),
                SCRATCH_PA,
                &[
                    0xf900_0022,
                    DSB_ISH,
                    tlbi,
                    DSB_ISH,
                    ISB,
                    0xf900_0024,
                    DSB_ISH,
                    tlbi,
                    DSB_ISH,
                    ISB,
                ],
            );
            let mut writer = interpreter(&m, 1, ap);
            for (phase, n) in [2, 2, 1].into_iter().enumerate() {
                if phase != 0 {
                    assert_eq!(writer.run(5).unwrap().retired, 5);
                }
                assert_eq!(vm.run(n).unwrap(), jit.run(n).unwrap());
                assert_eq!(vm.state(), jit.state());
                assert_eq!(jit.state().x[0], [1, 3, 3][phase]);
                assert_eq!(jit.stats().cache_flushes, 0);
            }
            assert_eq!(
                jit.state().sys.esr_el1 >> 26,
                if user { 0x20 } else { 0x21 }
            );
            assert_eq!(jit.state().sys.esr_el1 & 63, 0xf);
            assert_eq!(jit.state().sys.far_el1, 0x21000);
            assert_eq!(m.tlbi_broadcast_hub().ic_epoch(), 0);
            assert!(jit.stats().native_retired > 0);
        }
    }
}

#[test]
fn remote_ic_publishes_patch_even_after_log_overflow() {
    for ic in [0xd508_711f, 0xd50b_7521] {
        for overflow in [false, true] {
            let m = build_machine(TEST_RAM_MIB, 2);
            write_words(m.memory(), ENTRY_PA, &[ADD_ONE, BACK]);
            let s = CpuState {
                pc: ENTRY_PA,
                ..Default::default()
            };
            let mut jit = reader(&m, s.clone());
            let mut vm = interpreter(&m, 0, s);
            let mut ap = CpuState {
                pc: SCRATCH_PA,
                ..Default::default()
            };
            ap.x[1] = ENTRY_PA;
            ap.x[2] = ADD_TWO.into();
            write_words(
                m.memory(),
                SCRATCH_PA,
                &[0xb900_0022, 0xd50b_7b21, DSB_ISH, ic, DSB_ISH, ISB],
            );
            let mut writer = interpreter(&m, 1, ap);
            assert_eq!(vm.run(2).unwrap(), jit.run(2).unwrap());
            assert_eq!(jit.state().x[0], 1);
            assert!(jit.stats().native_retired > 0);
            let hub = m.tlbi_broadcast_hub();
            let before = hub.epoch();
            assert_eq!(writer.run(6).unwrap().retired, 6);
            assert_eq!(hub.epoch(), before + 1);
            assert_eq!(hub.ic_epoch(), 1);
            if overflow {
                for _ in 0..4200 {
                    hub.broadcast_tlbi(Invalidate::All, 0);
                }
            }
            assert_eq!(vm.run(2).unwrap(), jit.run(2).unwrap());
            assert_eq!(jit.state(), vm.state());
            assert_eq!(jit.state().x[0], 3);
            assert_eq!(jit.stats().cache_flushes, 1);
        }
    }
}

#[test]
fn sustained_tlbi_makes_progress_and_preserves_code() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};
    let m = build_machine(TEST_RAM_MIB, 2);
    write_words(m.memory(), ENTRY_PA, &[ADD_ONE, BACK]);
    let mut jit = reader(
        &m,
        CpuState {
            pc: ENTRY_PA,
            ..Default::default()
        },
    );
    assert_eq!(jit.run(32).unwrap().retired, 32);
    let hub = m.tlbi_broadcast_hub();
    let done = AtomicBool::new(false);
    let deadline = Instant::now() + Duration::from_secs(15);
    std::thread::scope(|scope| {
        let sender = scope.spawn(|| {
            while !done.load(Ordering::Acquire) && Instant::now() < deadline {
                hub.broadcast_tlbi(Invalidate::All, 0);
            }
        });
        while hub.epoch() < 300 && Instant::now() < deadline {
            std::thread::yield_now();
        }
        let start = hub.epoch();
        let mut total_retired = 0u64;
        while (total_retired < 512 || hub.epoch() == start) && Instant::now() < deadline {
            let result = jit.run(512).unwrap();
            assert_eq!(result.retired, 512);
            total_retired += result.retired;
            if hub.epoch() == start {
                std::thread::yield_now();
            }
        }
        done.store(true, Ordering::Release);
        sender.join().unwrap();
        assert!(Instant::now() < deadline);
        assert!(hub.epoch() > start);
        assert_eq!(jit.state().x[0], 16 + total_retired / 2);
        assert_eq!(jit.stats().cache_flushes, 0);
    });
}

/// Regression (a): PAC-only `HVC #0` preserves FastTlb & IBTC while updating PAC keys
/// bit-for-bit vs Interpreter. Only the non-PAC HVC forces a full flush.
#[test]
fn hvc_pac_key_rotation_preserves_fast_tlb_and_non_pac_hvc_flushes() {
    let mk = || {
        let mut cfg = Arm64MachineConfig::vmapple((TEST_RAM_MIB as u64) << 20);
        cfg.exec_config.pauth_policy = PauthPolicy::FullQarma5;
        Arm64Machine::new(cfg).unwrap()
    };
    let (m_vm, m_jit) = (mk(), mk());
    let (l1, l2, l3, fn_pa, d_pa) = (
        DATA_PA,
        DATA_PA + 0x4000,
        DATA_PA + 0x8000,
        RAM_BASE + 0x4_0000,
        RAM_BASE + 0x5_0000,
    );
    let code = [
        0xf940_01c6, // LDR X6, [X14]  (warm FastTlb)
        0xd63f_0120, // BLR X9         (warm IBTC)
        0xd400_0002, // HVC #0 (VMAPPLE_CPU_INITIALIZE)
        0xaa0b_03e0, // MOV X0, X11 (VMAPPLE_PAC_SET_B_KEYS)
        0xd400_0002, // HVC #0
        0xdac1_0424, // PACIB X4, X1
        0xaa0c_03e0, // MOV X0, X12 (SET_EL0_DIVERSIFIER_AT_EL1)
        0xd400_0002, // HVC #0
        0xdac1_0025, // PACIA X5, X1
        0xf940_01c7, // LDR X7, [X14]  (must hit FastTlb!)
        0xd63f_0120, // BLR X9         (must hit IBTC!)
        0xaa0d_03e0, // MOV X0, X13 (PSCI_VERSION — non-PAC HVC)
        0xd400_0002, // HVC #0         (must flush FastTlb!)
        0xd518_1010, // MSR SCTLR_EL1, X16 (unchanged)
        0xd518_200f, // MSR TTBR0_EL1, X15 (must isolate TTBR0)
        0xf940_01c8, // LDR X8, [X14]
    ];
    for m in [&m_vm, &m_jit] {
        let put = |pa, v: u64| m.memory().write_gpa(Gpa(pa), &v.to_le_bytes()).unwrap();
        put(l1, l2 | 3);
        put(l2, l3 | 3);
        put(l3 + 8 * 0x20, ENTRY_PA | 0x407);
        put(l3 + 8 * 0x21, fn_pa | 0x407);
        put(l3 + 8 * 0x22, d_pa | 0x407);
        put(d_pa, 0x1122_3344_5566_7788);
        write_words(m.memory(), ENTRY_PA, &code);
        write_words(m.memory(), fn_pa, &[0x9100_0694, 0xd65f_03c0]); // ADD X20,X20,#1; RET
    }
    let mut s = CpuState {
        pc: 0x20000,
        ..Default::default()
    };
    s.sys.sctlr_el1 = 1 | (1 << 31) | (1 << 30) | (1 << 27) | (1 << 13);
    s.sys.tcr_el1 = (2 << 32) | (2 << 30) | (25 << 16) | 25;
    (s.sys.ttbr0_el1, s.sys.mair_el1) = (l1, 0xff00);
    (s.x[0], s.x[1], s.x[2], s.x[4], s.x[5], s.x[9]) =
        (0xc100_0000, 1, 0xfeed_face, 0x20000, 0x21000, 0x21000);
    (s.x[11], s.x[12], s.x[13], s.x[14]) = (0xc100_0003, 0xc100_0005, 0x8400_0000, 0x22000);
    (s.x[15], s.x[16]) = ((1 << 48) | l1, s.sys.sctlr_el1);
    let (mut vm, mut jit) = (interpreter(&m_vm, 0, s.clone()), reader(&m_jit, s));
    assert_eq!(vm.run(4).unwrap(), jit.run(4).unwrap());
    let st0 = jit.stats();
    assert_eq!(vm.run(11).unwrap(), jit.run(11).unwrap());
    assert_eq!(jit.state(), vm.state());
    assert_eq!(jit.stats().slow_steps, st0.slow_steps);
    assert!(jit.state().keys.ib != 0 && jit.state().keys.ia != 0);
    assert!(jit.state().x[4] != 0x20000 && jit.state().x[5] != 0x21000);
    assert_eq!(jit.stats().fast_invalidations, st0.fast_invalidations);
    assert!(
        jit.stats().fast_hits > st0.fast_hits
            && jit.stats().chained_transitions > st0.chained_transitions
    );
    assert_eq!(vm.run(2).unwrap(), jit.run(2).unwrap());
    assert_eq!(jit.state(), vm.state());
    assert_eq!(jit.stats().fast_invalidations, st0.fast_invalidations + 1);
    assert_eq!(vm.run(3).unwrap(), jit.run(3).unwrap());
    assert_eq!(
        (jit.state(), jit.state().x[8]),
        (vm.state(), 0x1122_3344_5566_7788)
    );
    assert_eq!(jit.stats().fast_invalidations, st0.fast_invalidations + 1);
}

/// Regression (b): MMIO read/write and page-crossing RAM load/store do not wipe unrelated FastTlb/IBTC.
#[test]
fn mmio_and_page_crossing_accesses_preserve_unrelated_fast_tlb_and_ibtc() {
    let (m_vm, m_jit) = (
        build_machine(TEST_RAM_MIB, 1),
        build_machine(TEST_RAM_MIB, 1),
    );
    let (l1, l2, l3) = (DATA_PA, DATA_PA + 0x4000, DATA_PA + 0x8000);
    let (fn_pa, warm_pa, cross0, cross1) = (
        RAM_BASE + 0x4_0000,
        RAM_BASE + 0x5_0000,
        RAM_BASE + 0x6_0000,
        RAM_BASE + 0x7_0000,
    );
    let code = [
        0xf940_01c6, // LDR X6, [X14]  (warm unrelated RAM page)
        0xd63f_0120, // BLR X9         (warm IBTC)
        0xb940_0187, // LDR W7, [X12]  (MMIO device read: GICD_TYPER / PL011)
        0xb900_0188, // STR W8, [X12]  (MMIO device write)
        0xf900_01aa, // STR X10, [X13] (page-crossing 8B RAM store at page_end - 4)
        0xf940_01ab, // LDR X11, [X13] (page-crossing 8B RAM load at page_end - 4)
        0xf940_01cf, // LDR X15, [X14] (must STILL hit FastTlb!)
        0xd63f_0120, // BLR X9         (must STILL hit IBTC!)
    ];
    for m in [&m_vm, &m_jit] {
        let put = |pa, v: u64| m.memory().write_gpa(Gpa(pa), &v.to_le_bytes()).unwrap();
        put(l1, l2 | 3);
        put(l2, l3 | 3);
        put(l3 + 8 * 0x20, ENTRY_PA | 0x407);
        put(l3 + 8 * 0x21, fn_pa | 0x407);
        put(l3 + 8 * 0x22, warm_pa | 0x407);
        // AttrIndx=0 (MAIR byte 0 = 0x00 -> Device-nGnRnE -> page.flags == 0)
        put(l3 + 8 * 0x23, 0x0800_0000 | 0x403);
        put(l3 + 8 * 0x24, cross0 | 0x407);
        put(l3 + 8 * 0x25, cross1 | 0x407);
        put(warm_pa, 0xaaaa_bbbb_cccc_dddd);
        write_words(m.memory(), ENTRY_PA, &code);
        write_words(m.memory(), fn_pa, &[ADD_ONE, 0xd65f_03c0]);
    }
    let mut s = CpuState {
        pc: 0x20000,
        ..Default::default()
    };
    (s.sys.sctlr_el1, s.sys.ttbr0_el1, s.sys.mair_el1) = (1, l1, 0xff00);
    s.sys.tcr_el1 = (2 << 32) | (2 << 30) | (25 << 16) | 25;
    (s.x[9], s.x[10], s.x[12], s.x[13], s.x[14]) =
        (0x21000, 0xdead_beef_cafe_babe, 0x23008, 0x24ffc, 0x22000);
    let (mut vm, mut jit) = (interpreter(&m_vm, 0, s.clone()), reader(&m_jit, s));
    assert_eq!(vm.run(4).unwrap(), jit.run(4).unwrap());
    let st0 = jit.stats();
    assert_eq!(vm.run(8).unwrap(), jit.run(8).unwrap());
    assert_eq!(jit.state(), vm.state());
    assert_eq!(
        (jit.state().x[11], jit.state().x[15]),
        (0xdead_beef_cafe_babe, 0xaaaa_bbbb_cccc_dddd)
    );
    assert_eq!(
        (jit.stats().fast_invalidations, jit.stats().cache_flushes),
        (st0.fast_invalidations, 0)
    );
    assert!(
        jit.stats().fast_hits > st0.fast_hits
            && jit.stats().chained_transitions > st0.chained_transitions
    );
}

/// Regression (c): SMP IRQ arriving at native block `guard()` (`retired == 0`) delivers cleanly
/// without calling `clear_native()` (`cache_flushes == 0`).
#[test]
fn smp_irq_at_block_guard_preserves_code_cache_and_delivers_irq() {
    use fyrun_jit::{JitPlatform, Ram};
    use fyrun_types::{BusAccessResult, GicV3InterruptSink, GicV3IrqKind, VmmError};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct GuardIrqPlatform {
        inner: Arm64VcpuPlatform,
        gic: std::sync::Arc<GicV3>,
        arm: AtomicBool,
        ram_calls: AtomicUsize,
    }
    impl Platform for GuardIrqPlatform {
        fn read(&mut self, pa: Gpa, b: &mut [u8]) -> Result<BusAccessResult, VmmError> {
            self.inner.read(pa, b)
        }
        fn write(&mut self, pa: Gpa, b: &[u8]) -> Result<BusAccessResult, VmmError> {
            self.inner.write(pa, b)
        }
        fn pending_irq(&mut self, vcpu: u16) -> Result<Option<u32>, VmmError> {
            self.inner.pending_irq(vcpu)
        }
        fn pending_fiq(&mut self, vcpu: u16) -> Result<Option<u32>, VmmError> {
            self.inner.pending_fiq(vcpu)
        }
        fn irq_flag(&self, vcpu: u16) -> Option<std::sync::Arc<std::sync::atomic::AtomicU32>> {
            self.inner.irq_flag(vcpu)
        }
        fn exclusive_monitor(
            &self,
        ) -> Option<&std::sync::Arc<fyrun_arm64::atomic::ExclusiveMonitor>> {
            self.inner.exclusive_monitor()
        }
        fn is_ram_pa(&self, pa: Gpa, len: usize) -> bool {
            self.inner.is_ram_pa(pa, len)
        }
        fn is_smp(&self) -> bool {
            true
        }
        fn tlbi_sync(&self) -> Option<&std::sync::Arc<TlbiBroadcast>> {
            self.inner.tlbi_sync()
        }
    }
    impl JitPlatform for GuardIrqPlatform {
        fn ram(&self) -> Option<Ram<'_>> {
            // Fire PPI 30 right before native entry (after run_loop's take_irq() returned false)
            // so block guard() sees irq_pending != 0 and exits with retired == 0, slow == None.
            if self.arm.load(Ordering::Acquire)
                && self.ram_calls.fetch_add(1, Ordering::AcqRel) == 0
            {
                self.arm.store(false, Ordering::Release);
                self.gic
                    .set_irq(GicV3IrqKind::Ppi, 30, Some(0), true)
                    .unwrap();
            }
            self.inner.ram()
        }
    }

    let mut m = build_machine(TEST_RAM_MIB, 2);
    m.write_u32(GICD_CTLR, 3).unwrap();
    m.write_u32(GICR0_WAKER, 0).unwrap();
    m.write_u32(GICR0_IGROUPR0, 1 << 30).unwrap();
    m.write_u32(GICR0_ISENABLER0, 1 << 30).unwrap();
    for (reg, val) in [(ICC_PMR_EL1, 255), (ICC_IGRPEN1_EL1, 1)] {
        assert!(m.gic().sysreg_write(0, reg, val).unwrap());
    }
    write_words(m.memory(), ENTRY_PA, &[ADD_ONE, BACK]);
    write_words(m.memory(), VECTOR_PA + 0x280, &[ADD_TWO, 0xd69f_03e0]); // ADD X0,X0,#2; ERET
    let mut s = m.initial_cpu_state();
    s.x[0] = 0;
    s.pc = ENTRY_PA;
    s.sys.vbar_el1 = VECTOR_PA;
    s.pstate.daif = 0;
    let plat = GuardIrqPlatform {
        inner: m.vcpu_platform(0).unwrap(),
        gic: m.gic().clone(),
        arm: AtomicBool::new(false),
        ram_calls: AtomicUsize::new(0),
    };
    let mut jit = Tier1JitEngine::with_arena(m.config().exec_config, plat, 0, 1 << 20).unwrap();
    jit.replace_state(s).unwrap();
    // Warm the native loop block first.
    assert_eq!(jit.run(4).unwrap().retired, 4);
    let compiled_before = jit.stats().compiled_blocks;
    assert_eq!(jit.stats().cache_flushes, 0);
    // Arm guard-race IRQ: dispatch(3) hits cached ENTRY_PA (0 compile), guard() exits with
    // retired=0, slow=None, delivers IRQ, compiles & runs handler (+2; ERET), returning to ENTRY_PA.
    jit.platform().arm.store(true, Ordering::Release);
    assert_eq!(jit.run(3).unwrap().steps, 3);
    assert_eq!((jit.state().pc, jit.state().x[0]), (ENTRY_PA, 4));
    assert_eq!(jit.stats().cache_flushes, 0);
    assert_eq!(jit.stats().compiled_blocks, compiled_before + 1);
    m.gic()
        .set_irq(GicV3IrqKind::Ppi, 30, Some(0), false)
        .unwrap();
    // Resuming ENTRY_PA reuses the original cached block with 0 flushes and 0 recompiles.
    assert_eq!(jit.run(2).unwrap().retired, 2);
    assert_eq!(jit.state().x[0], 5);
    assert_eq!(jit.stats().cache_flushes, 0);
    assert_eq!(jit.stats().compiled_blocks, compiled_before + 1);
}

/// Regression (d): 256-line and 1,024-line `IC IVAU` broadcasts fit in `MAX_LOG = 4096`
/// without wrapping and cause 0 cache flushes on uncompiled pages.
#[test]
fn ic_ivau_1024_lines_no_overflow_and_zero_cache_flushes() {
    let m = build_machine(TEST_RAM_MIB, 2);
    write_words(m.memory(), ENTRY_PA, &[ADD_ONE, BACK]);
    let mut jit = reader(
        &m,
        CpuState {
            pc: ENTRY_PA,
            ..Default::default()
        },
    );
    assert_eq!(jit.run(8).unwrap().retired, 8);
    let hub = m.tlbi_broadcast_hub();
    let uncompiled = RAM_BASE + 0x8_0000;
    for line in 0..1024u64 {
        hub.broadcast_ic(Some(uncompiled + line * 64));
    }
    assert_eq!(hub.ic_epoch(), 1024);
    let inv0 = jit.stats().fast_invalidations;
    assert_eq!(jit.run(8).unwrap().retired, 8);
    assert_eq!(jit.state().x[0], 8);
    assert_eq!(
        (jit.stats().cache_flushes, jit.stats().fast_invalidations),
        (0, inv0)
    );
    // Direct ring boundary check: 4096 fits in List; 4097 wraps to FlushAll.
    let ring = TlbiBroadcast::new();
    let mut seen = 0u64;
    for i in 0..4096u64 {
        ring.broadcast_ic(Some(uncompiled + i * 4096));
    }
    assert!(matches!(
        ring.poll_with_ic(&mut seen),
        Some((fyrun_machine_arm64::smp::TlbiEvents::List(v), 4096)) if v.len() == 4096
    ));
    for i in 0..4097u64 {
        ring.broadcast_ic(Some(uncompiled + i * 4096));
    }
    assert!(matches!(
        ring.poll_with_ic(&mut seen),
        Some((fyrun_machine_arm64::smp::TlbiEvents::FlushAll, 8193))
    ));
}
