#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]

use crate::common::*;
use crate::common::{Bus, LeaseBus};
use fyrun_arm64::{CpuState, ExitReason, Interpreter, TranslationMode, default_macos_config};
use fyrun_jit::Tier1JitEngine;
use fyrun_machine_arm64::{Arm64SmpRunner, SmpEngineKind};
use fyrun_types::{Gpa, GuestMemory};
use std::sync::atomic::Ordering;

const FPSR_QC: u32 = 1 << 27;
const SEC_ENTRY_PA: u64 = RAM_BASE + 0x4000;

fn put_words(bus: &mut Bus, offset: usize, words: &[u32]) {
    for (slot, w) in bus.ram[offset..]
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(words)
    {
        slot.copy_from_slice(&w.to_le_bytes());
    }
}

#[test]
fn r2_01_saturating_neon_sets_fpsr_qc_interp_and_jit() {
    let cases = [
        (0x4e22_0c20u32, 100u128, 20u128, false), // sqadd v0.16b (no sat)
        (0x4e22_0c20u32, 120u128, 20u128, true),  // sqadd v0.16b (+sat)
        (0x4e22_2c20u32, 120u128, 200u128, true), // sqsub v0.16b (sat)
        (0x6e22_0c20u32, 200u128, 100u128, true), // uqadd v0.16b (+sat)
        (0x6e22_2c20u32, 10u128, 20u128, true),   // uqsub v0.16b (underflow sat)
        (0x4e62_0c20u32, 0x7fffu128, 1u128, true), // sqadd v0.8h (+sat)
        (0x4ea2_0c20u32, 0x7fff_ffffu128, 1u128, true), // sqadd v0.4s (+sat)
        (0x6ee2_0c20u32, u64::MAX as u128, 1u128, true), // uqadd v0.2d (+sat)
        (0x6ea2_2c20u32, 5u128, 4u128, false),    // uqsub v0.4s (no sat)
    ];
    let cfg = default_macos_config();
    for (word, v1, v2, expect_qc) in cases {
        let mut bus = Bus::new(8192);
        put_words(&mut bus, 0, &[word, 0x4e22_0c23]);
        let mut s = CpuState::default();
        s.sys.cpacr_el1 = 3 << 20;
        s.v[1] = v1;
        s.v[2] = v2;
        s.fpsr = 0;

        let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, bus.clone(), 0).unwrap();
        let mut jit = Tier1JitEngine::with_arena(cfg, LeaseBus::from_bus(&bus), 0, 65536).unwrap();
        vm.replace_state(s.clone()).unwrap();
        jit.replace_state(s).unwrap();
        assert_eq!(vm.run(1).unwrap().retired, 1);
        assert_eq!(jit.run(1).unwrap().retired, 1);
        assert_eq!(vm.state().v[0], jit.state().v[0], "word={word:#x}");
        assert_eq!(vm.state().fpsr, jit.state().fpsr, "word={word:#x}");
        assert_eq!(
            (vm.state().fpsr & FPSR_QC) != 0,
            expect_qc,
            "word={word:#x}"
        );
    }

    // Sticky QC: once set, a subsequent non-saturating op must NOT clear FPSR.QC.
    let mut bus = Bus::new(8192);
    put_words(&mut bus, 0, &[0x6e22_0c20, 0x4e64_0c60]); // uqadd (sat), then sqadd (no sat)
    let mut s = CpuState::default();
    s.sys.cpacr_el1 = 3 << 20;
    s.v[1] = 200;
    s.v[2] = 100;
    s.v[3] = 1;
    s.v[4] = 2;
    let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, bus.clone(), 0).unwrap();
    let mut jit = Tier1JitEngine::with_arena(cfg, LeaseBus::from_bus(&bus), 0, 65536).unwrap();
    vm.replace_state(s.clone()).unwrap();
    jit.replace_state(s).unwrap();
    assert_eq!(vm.run(2).unwrap().retired, 2);
    assert_eq!(jit.run(2).unwrap().retired, 2);
    assert_eq!(vm.state().fpsr & FPSR_QC, FPSR_QC);
    assert_eq!(jit.state().fpsr & FPSR_QC, FPSR_QC);
}

#[test]
fn r2_02_expired_timer_does_not_block_future_smp_deadline() {
    for kind in [SmpEngineKind::Interpreter, SmpEngineKind::Jit] {
        let mut machine = build_machine(TEST_RAM_MIB, 2);
        machine.write_u32(GICD_BASE, 0x32).unwrap();
        let gicr1 = GICR_BASE + 0x2_0000;
        machine.write_u32(gicr1 + 0x14, 0).unwrap();
        machine.write_u32(gicr1 + 0x1_0080, 0xffff_ffff).unwrap();
        machine.write_u32(gicr1 + 0x1_0100, 0x0800_0000).unwrap();
        // Pre-seed vCPU 0 with an already-expired virtual timer at tick 10 (now = 20).
        machine.timer().write_sysreg(0, 0xdf1a, 10).unwrap();
        machine.timer().write_sysreg(0, 0xdf19, 1).unwrap();
        machine.timer().advance_to_tick(20).unwrap();

        let (done_pa, time_pa) = (RESULT_PA, RESULT_PA + 8);
        let mut sec = Asm::new();
        sec.mov_imm(1, VECTOR_PA);
        sec.msr(0xc600, 1);
        sec.mov_imm32(1, 7);
        sec.msr(ICC_SRE_EL1, 1);
        sec.mov_imm32(1, 1);
        sec.msr(ICC_IGRPEN1_EL1, 1);
        sec.mov_imm32(1, 0xf8);
        sec.msr(ICC_PMR_EL1, 1);
        sec.mov_imm(1, 100);
        sec.msr(0xdf1a, 1); // CNTV_CVAL_EL0 = 100
        sec.mov_imm32(1, 1);
        sec.msr(CNTV_CTL_EL0, 1);
        // Keep IRQ masked across WFI (ARMv8 WFI wakes on pending ISR_EL1 regardless
        // of PSTATE.I). Unmasking before WFI races with BSP advancing past tick 100,
        // letting irq_h disable CNTV_CTL_EL0 and ERET back to WFI permanently.
        sec.wfi();
        sec.daif_clr(2);
        sec.mov_imm(2, done_pa);
        sec.mov_imm(3, 0xcafe_0001);
        sec.str64(3, 2, 0);
        sec.mrs(4, 0xdf02); // cntvct_el0
        sec.mov_imm(2, time_pa);
        sec.str64(4, 2, 0);
        sec.mov_imm(0, 0x8400_0002);
        sec.hvc(0);
        sec.label("sh");
        sec.b("sh");

        let mut irq_h = Asm::new();
        irq_h.mrs(20, ICC_IAR1_EL1);
        irq_h.mov_imm32(21, 0);
        irq_h.msr(CNTV_CTL_EL0, 21);
        irq_h.msr(ICC_EOIR1_EL1, 20);
        irq_h.eret();
        write_words(machine.memory(), VECTOR_PA, &vector_table(&irq_h.finish()));

        let mut bsp = Asm::new();
        bsp.mov_imm(0, 0xC400_0003);
        bsp.mov_imm(1, 1);
        bsp.mov_imm(2, SEC_ENTRY_PA);
        bsp.mov_imm(3, 0);
        bsp.hvc(0);
        bsp.mov_imm(2, done_pa);
        bsp.label("wait");
        bsp.ldr64(3, 2, 0);
        bsp.cbz(3, "wait", true);
        hvc_system_off(&mut bsp);

        write_words(machine.memory(), ENTRY_PA, &bsp.finish());
        write_words(machine.memory(), SEC_ENTRY_PA, &sec.finish());
        let out = Arm64SmpRunner::new(&machine, kind)
            .run(machine.initial_cpu_state(), 20_000_000)
            .unwrap();
        assert_eq!(out.vcpus[0].reason, ExitReason::SystemOff, "kind={kind:?}");
        assert_eq!(read_u64(machine.memory(), done_pa), 0xcafe_0001);
        assert!(read_u64(machine.memory(), time_pa) >= 100, "kind={kind:?}");
    }
}

#[test]
fn r2_03_restored_online_secondary_resumes_and_retires_work() {
    for kind in [SmpEngineKind::Interpreter, SmpEngineKind::Jit] {
        let src = build_machine(TEST_RAM_MIB, 2);
        let (done_pa, magic_pa) = (RESULT_PA, RESULT_PA + 8);
        let mut bsp = Asm::new();
        bsp.mov_imm(2, done_pa);
        bsp.label("wait");
        bsp.ldr64(3, 2, 0);
        bsp.cbz(3, "wait", true);
        hvc_system_off(&mut bsp);

        let mut sec = Asm::new();
        sec.mov_imm(2, magic_pa);
        sec.mov_imm(3, 0xdead_beef_cafe_babe);
        sec.str64(3, 2, 0);
        sec.mov_imm(2, done_pa);
        sec.mov_imm(3, 1);
        sec.str64(3, 2, 0);
        sec.mov_imm(0, 0x8400_0002);
        sec.hvc(0);
        sec.label("sh");
        sec.b("sh");

        write_words(src.memory(), ENTRY_PA, &bsp.finish());
        write_words(src.memory(), SEC_ENTRY_PA, &sec.finish());
        let mut regs = [0u64; 31];
        regs[0] = 0xC400_0003;
        regs[1] = 1;
        regs[2] = SEC_ENTRY_PA;
        src.psci().handle(0, &mut regs).unwrap();
        assert!(src.psci().take_secondary_start(1).unwrap().is_some());
        assert!(src.psci().is_online(1).unwrap());

        let cpu0 = src.initial_cpu_state();
        let mut cpu1 = src.initial_cpu_state();
        cpu1.pc = SEC_ENTRY_PA;
        let snap = src.save_smp_vmstate(&[cpu0, cpu1]).unwrap();

        let dst = build_machine(TEST_RAM_MIB, 2);
        let mut mem_buf = vec![0u8; 0x8000];
        src.memory().read_gpa(Gpa(ENTRY_PA), &mut mem_buf).unwrap();
        dst.memory().write_gpa(Gpa(ENTRY_PA), &mem_buf).unwrap();
        let cpus = dst.restore_smp_vmstate(&snap).unwrap();
        assert!(dst.psci().is_online(1).unwrap());
        assert!(dst.psci().secondary_start(1).unwrap().is_none());

        let out = Arm64SmpRunner::new(&dst, kind)
            .run_restored(&cpus, 20_000_000)
            .unwrap();
        assert_eq!(out.vcpus[0].reason, ExitReason::SystemOff);
        assert!(out.vcpus[1].retired > 0, "vcpu1 retired 0 on {kind:?}");
        assert_eq!(read_u64(dst.memory(), magic_pa), 0xdead_beef_cafe_babe);
    }
}

#[test]
fn r2_06_system_reset_and_machine_reset_clear_exclusive() {
    for kind in [SmpEngineKind::Interpreter, SmpEngineKind::Jit] {
        let machine = build_machine(TEST_RAM_MIB, 1);
        let mut asm = Asm::new();
        asm.mov_imm(1, DATA_PA);
        asm.emit(0xc85f_7c22); // ldxr x2, [x1]
        asm.mov_imm(0, 0x8400_0009); // PSCI_SYSTEM_RESET
        asm.hvc(0);
        write_words(machine.memory(), ENTRY_PA, &asm.finish());
        let plat = machine.vcpu_platform(0).unwrap();
        let out = match kind {
            SmpEngineKind::Whp => unreachable!("software engine differential"),
            SmpEngineKind::Interpreter => {
                let mut vm =
                    Interpreter::new(default_macos_config(), TranslationMode::SoftTlb, plat, 0)
                        .unwrap();
                vm.replace_state(machine.initial_cpu_state()).unwrap();
                vm.run(16).unwrap()
            }
            SmpEngineKind::Jit => {
                let mut jit = Tier1JitEngine::new(default_macos_config(), plat, 0).unwrap();
                jit.replace_state(machine.initial_cpu_state()).unwrap();
                jit.run(16).unwrap()
            }
        };
        assert_eq!(out.reason, ExitReason::SystemReset);
        assert_eq!(machine.monitor().active_flag().load(Ordering::SeqCst), 0);
    }

    let machine = build_machine(TEST_RAM_MIB, 1);
    machine
        .monitor()
        .record_with(0, DATA_PA, 8, || Ok::<_, ()>(42))
        .unwrap()
        .unwrap();
    assert_eq!(machine.monitor().active_flag().load(Ordering::SeqCst), 1);
    machine.reset().unwrap();
    assert_eq!(machine.monitor().active_flag().load(Ordering::SeqCst), 0);
}

#[test]
fn r2_07_xmm_probe_guards_invalid_and_empty_fetches() {
    let mut bus = Bus::new(8192);
    put_words(&mut bus, 0, &[0x4e22_8420, 0xd503_201f]); // add v0.16b, v1.16b, v2.16b; nop
    let mut jit =
        Tier1JitEngine::with_arena(default_macos_config(), LeaseBus::from_bus(&bus), 0, 65536)
            .unwrap();

    let mut s = CpuState::default();
    s.sys.cpacr_el1 = 3 << 20;
    jit.replace_state(s.clone()).unwrap();
    assert!(jit.run_one_block_checking_xmm(0).is_err());

    s.pc = 2; // unaligned
    jit.replace_state(s.clone()).unwrap();
    assert!(jit.run_one_block_checking_xmm(16).is_err());

    s.pc = 0x10_0000; // outside RAM window
    jit.replace_state(s.clone()).unwrap();
    assert!(jit.run_one_block_checking_xmm(16).is_err());

    s.pc = 0;
    jit.replace_state(s).unwrap();
    let (retired, ok) = jit.run_one_block_checking_xmm(16).unwrap();
    assert!(retired >= 1);
    assert!(ok);
}
