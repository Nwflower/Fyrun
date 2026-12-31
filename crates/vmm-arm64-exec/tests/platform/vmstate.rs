use crate::common::*;
use vmm_arm64_exec::platform::Arm64Machine;
use vmm_arm64_exec::{CpuState, ExitReason, GicV3InterruptSink};
use vmm_contracts::VMSTATE_MAGIC;

fn gic_enable(asm: &mut Asm) {
    asm.mov_imm(1, GICD_CTLR);
    asm.mov_imm32(2, 0x32);
    asm.str32(2, 1, 0);
    asm.mov_imm(1, GICD_BASE + 0x84);
    asm.mov_imm32(2, 0xffff_ffff);
    asm.str32(2, 1, 0);
    asm.mov_imm(1, GICD_BASE + 0x88);
    asm.mov_imm32(2, 0xffff_ffff);
    asm.str32(2, 1, 0);
    asm.mov_imm(1, GICR0_WAKER);
    asm.mov_imm32(2, 0);
    asm.str32(2, 1, 0);
    asm.mov_imm(1, GICR0_CTLR);
    asm.mov_imm32(2, 1);
    asm.str32(2, 1, 0);
    asm.mov_imm(1, GICR0_IGROUPR0);
    asm.mov_imm32(2, 0xffff_ffff);
    asm.str32(2, 1, 0);
    asm.mov_imm(1, GICR0_ISENABLER0);
    asm.mov_imm32(2, 0x4800_000f);
    asm.str32(2, 1, 0);
    asm.mov_imm(1, GICD_ISENABLER1);
    asm.mov_imm32(2, 0xffff_ffff);
    asm.str32(2, 1, 0);
    asm.mov_imm32(2, 7);
    asm.msr(ICC_SRE_EL1, 2);
    asm.mov_imm32(2, 0xf8);
    asm.msr(ICC_PMR_EL1, 2);
    asm.mov_imm32(2, 1);
    asm.msr(ICC_IGRPEN1_EL1, 2);
}

fn snapshot_program() -> Vec<u32> {
    let mut asm = Asm::new();
    asm.mov_imm(1, VECTOR_PA);
    asm.msr(0xc600, 1);
    gic_enable(&mut asm);
    asm.mov_imm(1, UART_BASE + 0x30);
    asm.mov_imm32(2, 0x301);
    asm.str32(2, 1, 0);
    asm.mov_imm(1, UART_IMSC);
    asm.mov_imm32(2, 0x10);
    asm.str32(2, 1, 0);
    for byte in *b"SNAP" {
        asm.mov_imm(1, UART_DR);
        asm.mov_imm32(2, u32::from(byte));
        asm.str32(2, 1, 0);
    }
    asm.mov_imm32(2, 0x7fff_ffff);
    asm.msr(CNTV_TVAL_EL0, 2);
    asm.mov_imm32(2, 1);
    asm.msr(CNTV_CTL_EL0, 2);
    asm.mov_imm32(2, 0x0300_0001);
    asm.msr(ICC_SGI1R_EL1, 2);
    asm.mov_imm(1, RESULT_PA);
    asm.mov_imm(2, 0x55aa);
    asm.str64(2, 1, 0);
    hvc_system_off(&mut asm);
    asm.finish()
}

fn check_snapshot_roundtrip(machine: &Arm64Machine, cpu: &CpuState, saved_now: u64) -> Vec<u8> {
    let snapshot = machine.save_vmstate(cpu).unwrap();
    assert_eq!(&snapshot[..8], &VMSTATE_MAGIC);
    assert_eq!(machine.uart().tx_bytes().unwrap(), b"SNAP");
    assert_eq!(machine.gic().pending_irq(0).unwrap(), Some(3));
    assert_eq!(machine.timer().now().unwrap(), saved_now);

    machine.uart().clear_tx().unwrap();
    machine.advance_time(1000).unwrap();
    machine
        .gic()
        .set_irq(vmm_arm64_exec::GicV3IrqKind::Spi, 33, None, false)
        .unwrap();
    assert!(machine.uart().tx_bytes().unwrap().is_empty());
    assert_ne!(machine.timer().now().unwrap(), saved_now);

    let restored_cpu = machine.restore_vmstate(&snapshot).unwrap();
    assert_eq!(&restored_cpu, cpu);
    assert_eq!(machine.uart().tx_bytes().unwrap(), b"SNAP");
    assert_eq!(machine.gic().pending_irq(0).unwrap(), Some(3));
    assert_eq!(machine.timer().now().unwrap(), saved_now);
    assert_eq!(machine.save_vmstate(&restored_cpu).unwrap(), snapshot);

    let mut bad = snapshot.clone();
    bad[0] ^= 0xff;
    assert!(machine.restore_vmstate(&bad).is_err());
    assert_eq!(machine.uart().tx_bytes().unwrap(), b"SNAP");
    snapshot
}

#[test]
fn interpreter_snapshot_restore_gic_timer_pl011_cpu() {
    let machine = build_machine(TEST_RAM_MIB, 1);
    write_words(machine.memory(), ENTRY_PA, &snapshot_program());
    machine.uart().receive_byte(b'Z').unwrap();
    let cpu = machine.initial_cpu_state();
    let (mut vm, outcome) = run_interpreter(machine, cpu, 1000);
    assert_eq!(outcome.reason, ExitReason::SystemOff);
    let saved_now = vm.platform().timer().now().unwrap();
    let snapshot = check_snapshot_roundtrip(vm.platform(), vm.state(), saved_now);

    let byte = vm.platform_mut().read_u32(UART_DR).unwrap() & 0xff;
    assert_eq!(byte, u32::from(b'Z'));

    let fresh = build_machine(TEST_RAM_MIB, 1);
    let fresh_cpu = fresh.restore_vmstate(&snapshot).unwrap();
    assert_eq!(&fresh_cpu, vm.state());
    assert_eq!(fresh.uart().tx_bytes().unwrap(), b"SNAP");
    assert_eq!(fresh.gic().pending_irq(0).unwrap(), Some(3));
    assert_eq!(fresh.timer().now().unwrap(), saved_now);
    assert_eq!(fresh.save_vmstate(&fresh_cpu).unwrap(), snapshot);
}

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
#[test]
fn jit_snapshot_restore_gic_timer_pl011_cpu() {
    let machine = build_machine(TEST_RAM_MIB, 1);
    write_words(machine.memory(), ENTRY_PA, &snapshot_program());
    machine.uart().receive_byte(b'Z').unwrap();
    let cpu = machine.initial_cpu_state();
    let (engine, outcome) = run_jit(machine, cpu, 1000);
    assert_eq!(outcome.reason, ExitReason::SystemOff);
    let saved_now = engine.platform().timer().now().unwrap();
    check_snapshot_roundtrip(engine.platform(), engine.state(), saved_now);
}

#[test]
fn cpu_state_snapshot_preserves_vectors_and_pauth_keys() {
    let machine = build_machine(TEST_RAM_MIB, 1);
    let mut cpu = CpuState {
        pc: RAM_BASE + 0x4444,
        ..CpuState::default()
    };
    cpu.x[3] = 0x1122_3344_5566_7788;
    cpu.sp_el0 = 0x8000;
    cpu.sp_el1 = 0x9000;
    cpu.pstate.nzcv = 0xa;
    cpu.pstate.daif = 0x3;
    cpu.v[7] = 0x0123_4567_89ab_cdef_fedc_ba98_7654_3210;
    cpu.keys.ia = 0x1111_2222_3333_4444_5555_6666_7777_8888;
    cpu.keys.ga = 0xaaaa_bbbb_cccc_dddd_eeee_ffff_0000_1111;
    cpu.sys.ttbr0_el1 = 0x4000;
    cpu.sys.tcr_el1 = 0x2a3220;
    cpu.sys.vbar_el1 = VECTOR_PA;
    cpu.sys.cntkctl_el1 = 0x3;
    let snapshot = machine.save_vmstate(&cpu).unwrap();
    let restored = machine.restore_vmstate(&snapshot).unwrap();
    assert_eq!(restored, cpu);
    assert_eq!(machine.save_vmstate(&restored).unwrap(), snapshot);
}
