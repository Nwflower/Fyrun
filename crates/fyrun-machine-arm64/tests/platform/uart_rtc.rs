use crate::common::*;
use fyrun_arm64::ExitReason;
use fyrun_machine_arm64::Arm64Machine;
use fyrun_machine_arm64::platform::vmapple_aux::{META_OFFSET, PVG_OFFSET};

fn gic_host_enable(machine: &mut Arm64Machine) {
    machine.write_u32(GICD_CTLR, 0x32).unwrap();
    machine.write_u32(GICD_BASE + 0x84, 0xffff_ffff).unwrap();
    machine.write_u32(GICD_BASE + 0x88, 0xffff_ffff).unwrap();
    machine.write_u32(GICR0_WAKER, 0).unwrap();
    machine.write_u32(GICR0_CTLR, 1).unwrap();
    machine.write_u32(GICR0_IGROUPR0, 0xffff_ffff).unwrap();
    machine.write_u32(GICR0_ISENABLER0, 0x4800_000f).unwrap();
    machine.write_u32(GICD_ISENABLER1, 0xffff_ffff).unwrap();
    machine.gic().sysreg_write(0, ICC_PMR_EL1, 0xf8).unwrap();
    machine.gic().sysreg_write(0, ICC_IGRPEN1_EL1, 1).unwrap();
}

#[test]
fn pl031_rtc_counter_match_and_spi34_irq_line() {
    let mut machine = build_machine(TEST_RAM_MIB, 1);
    gic_host_enable(&mut machine);
    machine.write_u32(RTC_BASE + 0x08, 1000).unwrap();
    assert_eq!(machine.read_u32(RTC_DR).unwrap(), 1000);
    machine.write_u32(RTC_BASE + 0x04, 1000).unwrap();
    assert_ne!(machine.read_u32(RTC_RIS).unwrap() & 1, 0);
    machine.write_u32(RTC_IMSC, 1).unwrap();
    assert_eq!(machine.gic().pending_irq(0).unwrap(), Some(34));
    machine.write_u32(RTC_ICR, 1).unwrap();
    assert_eq!(machine.read_u32(RTC_RIS).unwrap() & 1, 0);
    assert_eq!(machine.gic().pending_irq(0).unwrap(), None);
    machine.advance_time(24_000_000).unwrap();
    assert_eq!(machine.read_u32(RTC_DR).unwrap(), 1001);
    assert_eq!(machine.read_u32(RTC_BASE + 0x0c).unwrap(), 1);
    assert_eq!(machine.read_u32(RTC_BASE + 0xfe0).unwrap(), 0x31);
    assert_eq!(machine.read_u32(RTC_BASE + 0xffc).unwrap(), 0xb1);
}

#[test]
fn vmapple_aux_pvg_metadata_mmio_contracts() {
    let mut machine = build_machine(TEST_RAM_MIB, 2);
    let aux = AUX_BASE_PA;
    assert_eq!(machine.read_u32(aux).unwrap(), 2);
    assert_eq!(machine.read_u32(aux + 4).unwrap(), 2);
    let ram_lo = machine.read_u32(aux + 0x20).unwrap();
    let ram_hi = machine.read_u32(aux + 0x24).unwrap();
    assert_eq!(u64::from(ram_lo) | (u64::from(ram_hi) << 32), 16 << 20);
    let mut serial = Vec::new();
    for index in 0..12u64 {
        serial.push(machine.read_u8(aux + 0x500 + index).unwrap());
    }
    assert_eq!(serial, b"FYRUN0000001");
    let meta = aux + META_OFFSET;
    assert_eq!(
        machine.read_u64(meta).unwrap(),
        u64::from_le_bytes(*b"VMMETA01")
    );
    assert_eq!(machine.read_u64(meta + 8).unwrap(), RAM_BASE);
    assert_eq!(machine.read_u64(meta + 16).unwrap(), 16 << 20);
    assert_eq!(machine.read_u32(meta + 0x28).unwrap(), 12);
    let pvg = aux + PVG_OFFSET;
    assert_eq!(machine.read_u32(pvg + 0x100).unwrap(), 0);
    assert_eq!(machine.read_u32(pvg).unwrap(), 1);
    assert_eq!(machine.read_u32(pvg + 4).unwrap(), 640);
    assert_eq!(machine.read_u32(pvg + 8).unwrap(), 480);
    machine.write_u32(pvg + 0x40, 0x55).unwrap();
    assert_eq!(machine.read_u32(pvg + 0x44).unwrap(), 0x55);
    assert_eq!(machine.read_u32(pvg + 0x48).unwrap(), 1);
    machine.write_u32(aux + 0x300, 0x1234_5678).unwrap();
    assert_eq!(machine.read_u32(aux + 0x300).unwrap(), 0x1234_5678);
}

#[test]
fn pl011_primecell_ids_and_loopback_rx_irq() {
    let mut machine = build_machine(TEST_RAM_MIB, 1);
    let ids = [
        (0xfe0, 0x11),
        (0xfe4, 0x10),
        (0xfe8, 0x14),
        (0xfec, 0x00),
        (0xff0, 0x0d),
        (0xff4, 0xf0),
        (0xff8, 0x05),
        (0xffc, 0xb1),
    ];
    for (offset, expected) in ids {
        assert_eq!(machine.read_u32(UART_BASE + offset).unwrap(), expected);
    }
    gic_host_enable(&mut machine);
    machine.write_u32(UART_BASE + 0x30, 0x381).unwrap(); // UARTEN | TXE | RXE | LBE
    machine.write_u32(UART_IMSC, 0x10).unwrap();
    machine.write_u32(UART_DR, u32::from(b'L')).unwrap();
    assert_eq!(machine.gic().pending_irq(0).unwrap(), Some(33));
    assert_eq!(machine.read_u32(UART_BASE + 0x18).unwrap() & 0x10, 0);
    assert_eq!(machine.read_u32(UART_DR).unwrap() & 0xff, u32::from(b'L'));
    assert_eq!(machine.read_u32(UART_BASE + 0x18).unwrap() & 0x10, 0x10);
    assert_eq!(machine.gic().pending_irq(0).unwrap(), None);
    machine.write_u32(UART_ICR, 0x10).unwrap();
}

#[test]
fn guest_reads_aux_metadata_and_pl031_counter() {
    let machine = build_machine(TEST_RAM_MIB, 1);
    let mut asm = Asm::new();
    asm.mov_imm(1, AUX_BASE_PA + META_OFFSET);
    asm.ldr32(2, 1, 0);
    asm.mov_imm(3, RESULT_PA);
    asm.str32(2, 3, 0);
    asm.mov_imm(1, AUX_BASE_PA + META_OFFSET + 8);
    asm.ldr64(2, 1, 0);
    asm.str64(2, 3, 8);
    asm.mov_imm(1, RTC_BASE + 0x08);
    asm.mov_imm32(2, 42);
    asm.str32(2, 1, 0);
    asm.mov_imm(1, RTC_BASE);
    asm.ldr32(2, 1, 0);
    asm.str32(2, 3, 16);
    hvc_system_off(&mut asm);
    write_words(machine.memory(), ENTRY_PA, &asm.finish());
    let cpu = machine.initial_cpu_state();
    let (vm, outcome) = run_interpreter(machine, cpu, 200);
    assert_eq!(outcome.reason, ExitReason::SystemOff);
    let memory = vm.platform().memory();
    assert_eq!(read_u32(memory, RESULT_PA), u32::from_le_bytes(*b"VMME"));
    assert_eq!(read_u64(memory, RESULT_PA + 8), RAM_BASE);
    assert_eq!(read_u32(memory, RESULT_PA + 16), 42);
}
