use crate::common::*;
use fyrun_arm64::ExitReason;
use fyrun_machine_arm64::platform::Arm64Machine;
use fyrun_types::{Gpa, GuestMemory};
use std::sync::atomic::Ordering;

const LPI_CONFIG_PA: u64 = DATA_PA + 0x1000;
const CMD_Q_PA: u64 = DATA_PA + 0x2000;
const DEV_TBL_PA: u64 = DATA_PA + 0x4000;
const COLL_TBL_PA: u64 = DATA_PA + 0x5000;
const ITT_PA: u64 = DATA_PA + 0x6000;
const PEND0_PA: u64 = DATA_PA;
const PEND1_PA: u64 = DATA_PA + 0x1_0000;

fn gic_host_enable_vcpu(machine: &mut Arm64Machine, vcpu: u16) {
    if vcpu == 0 {
        machine.write_u32(GICD_CTLR, 0x32).unwrap();
        machine.write_u32(GICD_BASE + 0x84, 0xffff_ffff).unwrap();
        machine.write_u32(GICD_BASE + 0x88, 0xffff_ffff).unwrap();
        machine.write_u32(GICD_ISENABLER1, 0xffff_ffff).unwrap();
    }
    let frame = GICR_BASE + u64::from(vcpu) * 0x2_0000;
    machine.write_u32(frame + 0x14, 0).unwrap();
    machine.write_u32(frame, 1).unwrap();
    machine.write_u32(frame + 0x1_0080, 0xffff_ffff).unwrap();
    machine.write_u32(frame + 0x1_0100, 0x4800_000f).unwrap();
    machine.gic().sysreg_write(vcpu, ICC_PMR_EL1, 0xf8).unwrap();
    machine
        .gic()
        .sysreg_write(vcpu, ICC_IGRPEN1_EL1, 1)
        .unwrap();
}

fn write_commands(machine: &mut Arm64Machine, start: usize, packets: &[[u64; 4]]) {
    let mut bytes = Vec::with_capacity(packets.len() * 32);
    for packet in packets {
        for word in packet {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
    }
    machine
        .memory()
        .write_gpa(Gpa(CMD_Q_PA + (start * 32) as u64), &bytes)
        .unwrap();
    let end = start + packets.len();
    machine.write_u64(ITS_CWRITER, (end * 32) as u64).unwrap();
}

#[test]
fn lpi_eoimode1_repeated_delivery_without_dir() {
    let mut machine = build_machine(TEST_RAM_MIB, 1);
    gic_host_enable_vcpu(&mut machine, 0);
    machine
        .memory()
        .write_gpa(Gpa(LPI_CONFIG_PA), &[0xa1])
        .unwrap();
    machine
        .write_u64(GICR0_PROPBASER, LPI_CONFIG_PA | 0xf)
        .unwrap();
    machine.write_u32(ITS_CTLR, 1).unwrap();
    machine.map_msi_event(0x30, 0, 8192, 0).unwrap();
    machine.gic().deliver_msi(0x30, 0).unwrap();
    assert_eq!(machine.gic().pending_irq(0).unwrap(), Some(8192));
    machine.gic().sysreg_write(0, ICC_CTLR_EL1, 0x2).unwrap();
    let first = machine.gic().sysreg_read(0, ICC_IAR1_EL1).unwrap().unwrap();
    assert_eq!(first, 8192);
    machine.gic().sysreg_write(0, ICC_EOIR1_EL1, first).unwrap();
    assert_eq!(machine.gic().pending_irq(0).unwrap(), None);
    machine.gic().deliver_msi(0x30, 0).unwrap();
    assert_eq!(machine.gic().pending_irq(0).unwrap(), Some(8192));
    let second = machine.gic().sysreg_read(0, ICC_IAR1_EL1).unwrap().unwrap();
    assert_eq!(second, 8192);
}

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
#[test]
fn jit_stale_irq_flag_resyncs_and_progresses() {
    let mut machine = build_machine(TEST_RAM_MIB, 1);
    gic_host_enable_vcpu(&mut machine, 0);
    machine
        .memory()
        .write_gpa(Gpa(LPI_CONFIG_PA), &[0xa1])
        .unwrap();
    machine
        .write_u64(GICR0_PROPBASER, LPI_CONFIG_PA | 0xf)
        .unwrap();
    machine.write_u32(ITS_CTLR, 1).unwrap();
    machine.map_msi_event(0x30, 0, 8192, 0).unwrap();
    machine.gic().deliver_msi(0x30, 0).unwrap();
    assert_eq!(machine.gic().pending_irq(0).unwrap(), Some(8192));
    assert_eq!(
        machine.gic().irq_flag(0).unwrap().load(Ordering::Acquire),
        1
    );
    machine
        .memory()
        .write_gpa(Gpa(LPI_CONFIG_PA), &[0x00])
        .unwrap();
    assert_eq!(
        machine.gic().irq_flag(0).unwrap().load(Ordering::Acquire),
        1
    );
    let mut asm = Asm::new();
    asm.daif_clr(2);
    asm.mov_imm(1, RESULT_PA);
    asm.mov_imm32(2, 0x600d);
    asm.str64(2, 1, 0);
    hvc_system_off(&mut asm);
    write_words(machine.memory(), ENTRY_PA, &asm.finish());
    let cpu = machine.initial_cpu_state();
    let (engine, outcome) = run_jit(machine, cpu, 1000);
    assert_eq!(outcome.reason, ExitReason::SystemOff);
    assert_eq!(read_u64(engine.platform().memory(), RESULT_PA), 0x600d);
    assert!(outcome.retired > 0);
    assert_eq!(
        engine
            .platform()
            .gic()
            .irq_flag(0)
            .unwrap()
            .load(Ordering::Acquire),
        0
    );
}

#[test]
fn its_int_pending_table_error_stalls_command_queue() {
    let mut machine = build_machine(TEST_RAM_MIB, 1);
    gic_host_enable_vcpu(&mut machine, 0);
    machine
        .memory()
        .write_gpa(Gpa(LPI_CONFIG_PA), &[0xa1])
        .unwrap();
    machine
        .write_u64(GICR0_PROPBASER, LPI_CONFIG_PA | 0xf)
        .unwrap();
    machine.write_u64(GICR_BASE + 0x78, 0x8000_0000).unwrap();
    machine
        .write_u64(ITS_BASER0, DEV_TBL_PA | (1 << 63))
        .unwrap();
    machine
        .write_u64(ITS_BASER1, COLL_TBL_PA | (1 << 63))
        .unwrap();
    let devid = 0x30u64;
    let packets: [[u64; 4]; 5] = [
        [(devid << 32) | 0x08, 7, ITT_PA | (1 << 63), 0],
        [0x09, 0, 1u64 << 63, 0],
        [(devid << 32) | 0x0a, 8192u64 << 32, 0, 0],
        [(devid << 32) | 0x03, 0, 0, 0],
        [0x05, 0, 0, 0],
    ];
    write_commands(&mut machine, 0, &packets);
    machine.write_u64(ITS_CBASER, CMD_Q_PA | (1 << 63)).unwrap();
    assert!(machine.write_u32(ITS_CTLR, 1).is_err());
    assert_ne!(machine.read_u64(ITS_CREADR).unwrap() & 1, 0);
    assert_eq!(machine.gic().pending_irq(0).unwrap(), None);
}

#[test]
fn its_movi_and_movall_migrate_pending_tables() {
    let mut machine = build_machine(TEST_RAM_MIB, 2);
    gic_host_enable_vcpu(&mut machine, 0);
    gic_host_enable_vcpu(&mut machine, 1);
    let mut cfg = [0u8; 16];
    cfg[0] = 0xa1;
    cfg[1] = 0xa1;
    machine
        .memory()
        .write_gpa(Gpa(LPI_CONFIG_PA), &cfg)
        .unwrap();
    for (vcpu, pend) in [(0u64, PEND0_PA), (1u64, PEND1_PA)] {
        let frame = GICR_BASE + vcpu * 0x2_0000;
        machine
            .write_u64(frame + 0x70, LPI_CONFIG_PA | 0xf)
            .unwrap();
        machine.write_u64(frame + 0x78, pend).unwrap();
    }
    machine
        .write_u64(ITS_BASER0, DEV_TBL_PA | (1 << 63))
        .unwrap();
    machine
        .write_u64(ITS_BASER1, COLL_TBL_PA | (1 << 63))
        .unwrap();
    let devid = 0x30u64;
    let initial: [[u64; 4]; 5] = [
        [(devid << 32) | 0x08, 7, ITT_PA | (1 << 63), 0],
        [0x09, 0, 1u64 << 63, 0],
        [0x09, 0, (1u64 << 63) | (1u64 << 16) | 1, 0],
        [(devid << 32) | 0x0a, 8192u64 << 32, 0, 0],
        [0x05, 0, 0, 0],
    ];
    write_commands(&mut machine, 0, &initial);
    machine.write_u64(ITS_CBASER, CMD_Q_PA | (1 << 63)).unwrap();
    machine.write_u32(ITS_CTLR, 1).unwrap();
    machine.gic().deliver_msi(0x30, 0).unwrap();
    assert_eq!(machine.gic().pending_irq(0).unwrap(), Some(8192));
    assert_eq!(machine.gic().pending_irq(1).unwrap(), None);
    assert_eq!(read_u8(machine.memory(), PEND0_PA + 0x400) & 1, 1);
    assert_eq!(read_u8(machine.memory(), PEND1_PA + 0x400) & 1, 0);

    let movi: [[u64; 4]; 2] = [[(devid << 32) | 0x01, 0, 1, 0], [0x05, 0, 0, 0]];
    write_commands(&mut machine, 5, &movi);
    assert_eq!(read_u8(machine.memory(), PEND0_PA + 0x400) & 1, 0);
    assert_eq!(read_u8(machine.memory(), PEND1_PA + 0x400) & 1, 1);
    assert_eq!(machine.gic().pending_irq(0).unwrap(), None);
    assert_eq!(machine.gic().pending_irq(1).unwrap(), Some(8192));
    assert_ne!(
        machine.gic().irq_flag(1).unwrap().load(Ordering::Acquire),
        0
    );
    assert_eq!(machine.gic().acknowledge(1).unwrap(), 8192);
    machine.gic().sysreg_write(1, ICC_EOIR1_EL1, 8192).unwrap();
    assert_eq!(read_u8(machine.memory(), PEND1_PA + 0x400) & 1, 0);

    machine.map_msi_event(0x31, 0, 8193, 0).unwrap();
    machine.gic().deliver_msi(0x31, 0).unwrap();
    assert_eq!(machine.gic().pending_irq(0).unwrap(), Some(8193));
    assert_eq!(read_u8(machine.memory(), PEND0_PA + 0x400) & 2, 2);
    let movall: [[u64; 4]; 2] = [[0x0e, 0, 0, 1u64 << 16], [0x05, 0, 0, 0]];
    write_commands(&mut machine, 7, &movall);
    assert_eq!(read_u8(machine.memory(), PEND0_PA + 0x400) & 2, 0);
    assert_eq!(read_u8(machine.memory(), PEND1_PA + 0x400) & 2, 2);
    assert_eq!(machine.gic().pending_irq(0).unwrap(), None);
    assert_eq!(machine.gic().pending_irq(1).unwrap(), Some(8193));
    assert_eq!(machine.gic().acknowledge(1).unwrap(), 8193);
    assert_eq!(read_u8(machine.memory(), PEND1_PA + 0x400) & 2, 0);
}
