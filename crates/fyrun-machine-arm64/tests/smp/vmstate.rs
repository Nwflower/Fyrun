#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]

use crate::common::*;
use fyrun_arm64::{CpuState, ExitReason};
use fyrun_machine_arm64::{Arm64SmpRunner, SmpEngineKind};

const SEC_ENTRY_PA: u64 = RAM_BASE + 0x4000;
const GPU_SLOT: u8 = 0x04;
const BLK_SLOT: u8 = 0x06;
const GPU_BAR0: u64 = PCI_MMIO_PA;
const GPU_BAR2: u64 = 0x8000_0000;
const GPU_BAR4: u64 = PCI_MMIO_PA + 0x0040_0000;

#[test]
fn b07_gpu_restore_after_sibling_relocation_and_conflict_rollback() {
    let mut machine = build_machine(TEST_RAM_MIB, 1);
    machine
        .write_u32(ecam(GPU_SLOT, 0, 0x10), GPU_BAR0 as u32)
        .unwrap();
    machine
        .write_u32(ecam(GPU_SLOT, 0, 0x18), GPU_BAR2 as u32)
        .unwrap();
    machine
        .write_u32(ecam(GPU_SLOT, 0, 0x20), GPU_BAR4 as u32)
        .unwrap();
    machine.write_u16(ecam(GPU_SLOT, 0, 0x04), 6).unwrap();
    let cpu = machine.initial_cpu_state();
    let snap = machine.save_vmstate(&cpu).unwrap();

    // Disable GPU MEM and move virtio-blk BAR0 into GPU's old 0x5000_0000 slot.
    machine.write_u16(ecam(GPU_SLOT, 0, 0x04), 0).unwrap();
    machine
        .write_u32(ecam(BLK_SLOT, 0, 0x10), GPU_BAR0 as u32)
        .unwrap();
    machine.write_u16(ecam(BLK_SLOT, 0, 0x04), 6).unwrap();

    // Restoring original snapshot MUST vacate virtio-blk and succeed cleanly!
    let restored = machine.restore_vmstate(&snap).unwrap();
    assert_eq!(restored, cpu);
    assert_eq!(
        machine.read_u32(ecam(GPU_SLOT, 0, 0x10)).unwrap(),
        GPU_BAR0 as u32
    );
    assert_eq!(machine.read_u16(ecam(GPU_SLOT, 0, 0x04)).unwrap(), 6);

    // Conflict-injection rollback test: corrupt header -> restore fails cleanly,
    // GPU is NOT left quiesced, and subsequent save_vmstate() succeeds!
    let mut bad = snap.clone();
    *bad.last_mut().unwrap() ^= 0xff;
    assert!(machine.restore_vmstate(&bad).is_err());
    let after = machine.save_vmstate(&restored).unwrap();
    assert_eq!(after, snap);
}

#[test]
fn b08_psci_cpu_on_off_on_cycle_and_exact_final_budget_system_off() {
    for kind in [SmpEngineKind::Interpreter, SmpEngineKind::Jit] {
        let machine = build_machine(TEST_RAM_MIB, 2);
        let (boot_cnt, ctx_seen, done) = (RESULT_PA, RESULT_PA + 8, RESULT_PA + 16);

        // Secondary records context_id, increments boot_cnt, signals done, then CPU_OFF.
        let mut sec = Asm::new();
        sec.mov_imm(1, ctx_seen);
        sec.str64(0, 1, 0);
        sec.mov_imm(2, boot_cnt);
        sec.ldr64(3, 2, 0);
        sec.add_imm(3, 3, 1);
        sec.str64(3, 2, 0);
        sec.mov_imm(4, done);
        sec.str64(3, 4, 0);
        sec.mov_imm(0, 0x8400_0002); // PSCI_CPU_OFF
        sec.hvc(0);
        sec.label("sh");
        sec.b("sh");

        let mut bsp = Asm::new();
        // Boot #1 with context_id = 0x1111
        bsp.mov_imm(0, 0xC400_0003);
        bsp.mov_imm(1, 1);
        bsp.mov_imm(2, SEC_ENTRY_PA);
        bsp.mov_imm(3, 0x1111);
        bsp.hvc(0);
        bsp.mov_imm(4, done);
        bsp.label("w1");
        bsp.ldr64(5, 4, 0);
        bsp.cmp_imm(5, 1);
        bsp.bcond(COND_NE, "w1");
        // Poll affinity_info until CPU 1 is OFF (1), then reboot with 0x2222.
        bsp.label("wait_off");
        bsp.mov_imm(0, 0xC400_0004);
        bsp.mov_imm(1, 1);
        bsp.mov_imm(2, 0);
        bsp.hvc(0);
        bsp.cmp_imm(0, 1);
        bsp.bcond(COND_NE, "wait_off");
        bsp.mov_imm(0, 0xC400_0003);
        bsp.mov_imm(1, 1);
        bsp.mov_imm(2, SEC_ENTRY_PA);
        bsp.mov_imm(3, 0x2222);
        bsp.hvc(0);
        bsp.label("w2");
        bsp.ldr64(5, 4, 0);
        bsp.cmp_imm(5, 2);
        bsp.bcond(COND_NE, "w2");
        hvc_system_off(&mut bsp);

        write_words(machine.memory(), ENTRY_PA, &bsp.finish());
        write_words(machine.memory(), SEC_ENTRY_PA, &sec.finish());
        let out = Arm64SmpRunner::new(&machine, kind)
            .run(machine.initial_cpu_state(), 5_000_000)
            .unwrap();
        assert_eq!(out.vcpus[0].reason, ExitReason::SystemOff);
        assert_eq!(read_u64(machine.memory(), boot_cnt), 2);
        assert_eq!(read_u64(machine.memory(), ctx_seen), 0x2222);
    }

    // Exact-final-budget-instruction SYSTEM_OFF must return SystemOff, NOT Budget.
    let machine = build_machine(TEST_RAM_MIB, 1);
    let mut asm = Asm::new();
    asm.mov_imm(0, 0x8400_0008); // 2 insns for 0x8400_0008
    asm.hvc(0);
    let words = asm.finish();
    let count = words.len() as u64;
    write_words(machine.memory(), ENTRY_PA, &words);
    for kind in [SmpEngineKind::Interpreter, SmpEngineKind::Jit] {
        let out = Arm64SmpRunner::new(&machine, kind)
            .run(machine.initial_cpu_state(), count)
            .unwrap();
        assert_eq!(out.vcpus[0].reason, ExitReason::SystemOff, "kind={kind:?}");
    }
}

#[test]
fn b09_smp_timer_driven_wfi_wakeup_without_sgi() {
    for kind in [SmpEngineKind::Interpreter, SmpEngineKind::Jit] {
        let mut machine = build_machine(TEST_RAM_MIB, 2);
        machine.write_u32(GICD_BASE, 0x32).unwrap();
        machine.write_u32(GICR0_WAKER, 0).unwrap();
        machine
            .write_u32(GICR_BASE + 0x1_0080, 0xffff_ffff)
            .unwrap();
        machine
            .write_u32(GICR_BASE + 0x1_0100, 0x0800_0000)
            .unwrap(); // PPI 27

        let mut handler = Asm::new();
        handler.mrs(20, ICC_IAR1_EL1);
        handler.mov_imm(21, RESULT_PA);
        handler.str64(20, 21, 0);
        handler.mov_imm32(22, 0);
        handler.msr(CNTV_CTL_EL0, 22);
        handler.msr(ICC_EOIR1_EL1, 20);
        handler.eret();
        write_words(
            machine.memory(),
            VECTOR_PA,
            &vector_table(&handler.finish()),
        );

        // Secondary just sleeps in WFI while BSP arms its virtual timer PPI 27 and waits in WFI.
        let mut sec = Asm::new();
        sec.wfi();
        sec.mov_imm(0, 0x8400_0002);
        sec.hvc(0);
        sec.label("sh");
        sec.b("sh");

        let mut bsp = Asm::new();
        bsp.mov_imm(0, 0xC400_0003);
        bsp.mov_imm(1, 1);
        bsp.mov_imm(2, SEC_ENTRY_PA);
        bsp.mov_imm(3, 0);
        bsp.hvc(0);
        bsp.mov_imm(1, VECTOR_PA);
        bsp.msr(0xc600, 1);
        bsp.mov_imm32(2, 7);
        bsp.msr(ICC_SRE_EL1, 2);
        bsp.mov_imm32(2, 0xf8);
        bsp.msr(ICC_PMR_EL1, 2);
        bsp.mov_imm32(2, 1);
        bsp.msr(ICC_IGRPEN1_EL1, 2);
        bsp.mov_imm32(2, 100);
        bsp.msr(CNTV_TVAL_EL0, 2);
        bsp.mov_imm32(2, 1);
        bsp.msr(CNTV_CTL_EL0, 2);
        bsp.daif_clr(2);
        bsp.wfi();
        hvc_system_off(&mut bsp);

        write_words(machine.memory(), ENTRY_PA, &bsp.finish());
        write_words(machine.memory(), SEC_ENTRY_PA, &sec.finish());
        let out = Arm64SmpRunner::new(&machine, kind)
            .run(machine.initial_cpu_state(), 200_000)
            .unwrap();
        assert_eq!(out.vcpus[0].reason, ExitReason::SystemOff);
        assert_eq!(read_u64(machine.memory(), RESULT_PA), 27);
        assert!(machine.timer().now().unwrap() >= 100);
    }
}

#[test]
fn b13_smp_multivcpu_vmstate_roundtrip_and_v1_cpu_migration() {
    let machine = build_machine(TEST_RAM_MIB, 2);
    let mut cpu0 = machine.initial_cpu_state();
    cpu0.x[5] = 0x1111_2222_3333_4444;
    cpu0.fpcr = 0x0340_0000;
    cpu0.fpsr = 0x0800_001f;
    let mut cpu1 = CpuState {
        pc: SEC_ENTRY_PA,
        ..CpuState::default()
    };
    cpu1.x[7] = 0xaaaa_bbbb_cccc_dddd;
    cpu1.v[3] = 0xdead_beef_cafe_babe_0123_4567_89ab_cdef;

    let snap = machine
        .save_smp_vmstate(&[cpu0.clone(), cpu1.clone()])
        .unwrap();
    let restored = machine.restore_smp_vmstate(&snap).unwrap();
    assert_eq!(restored, vec![cpu0, cpu1]);

    // Verify v1 CPU snapshot payload (missing fpcr/fpsr) migrates cleanly with fpcr=fpsr=0.
    let mut v1_payload = Vec::new();
    v1_payload.extend_from_slice(&1u32.to_le_bytes()); // version = 1
    for _ in 0..31 {
        v1_payload.extend_from_slice(&0u64.to_le_bytes());
    }
    v1_payload.extend_from_slice(&0x8000u64.to_le_bytes()); // sp_el0
    v1_payload.extend_from_slice(&0x9000u64.to_le_bytes()); // sp_el1
    v1_payload.extend_from_slice(&ENTRY_PA.to_le_bytes()); // pc
    v1_payload.extend_from_slice(&[0, 15, 1, 1]); // pstate (EL1h)
    for _ in 0..32 {
        v1_payload.extend_from_slice(&0u128.to_le_bytes());
    }
    for _ in 0..16 {
        v1_payload.extend_from_slice(&0u64.to_le_bytes());
    }
    for _ in 0..5 {
        v1_payload.extend_from_slice(&0u128.to_le_bytes());
    }
    let codec =
        fyrun_machine_arm64::platform::codec::CpuStateCodec::new("cpu0", CpuState::default());
    fyrun_types::VmStateCodec::load_from(&codec, 1, &mut v1_payload.as_slice()).unwrap();
    let migrated = codec.take().unwrap();
    assert_eq!(migrated.sp_el0, 0x8000);
    assert_eq!(migrated.sp_el1, 0x9000);
    assert_eq!(migrated.pc, ENTRY_PA);
    assert_eq!(migrated.fpcr, 0);
    assert_eq!(migrated.fpsr, 0);
}
