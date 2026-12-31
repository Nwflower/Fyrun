use crate::common::*;
use fyrun_arm64::{ExitReason, GicV3InterruptSink, GicV3IrqKind, Platform};
use fyrun_machine_arm64::Arm64Machine;
use fyrun_machine_arm64::platform::{build_vmapple_fdt, parse_header};
use fyrun_types::Gpa;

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

fn irq_handler(extra: impl FnOnce(&mut Asm)) -> Vec<u32> {
    let mut h = Asm::new();
    h.mrs(20, ICC_IAR1_EL1);
    h.mov_imm(21, RESULT_PA);
    h.str64(20, 21, 0);
    extra(&mut h);
    h.msr(ICC_EOIR1_EL1, 20);
    h.eret();
    h.finish()
}

fn install_program(machine: &Arm64Machine, main: Vec<u32>, handler: Vec<u32>) {
    write_words(machine.memory(), ENTRY_PA, &main);
    write_words(machine.memory(), VECTOR_PA, &vector_table(&handler));
}

fn main_with_fdt_check() -> Asm {
    let mut asm = Asm::new();
    asm.ldr32(1, 0, 0);
    asm.mov_imm(2, RESULT_PA + 16);
    asm.str32(1, 2, 0);
    asm.mov_imm(1, VECTOR_PA);
    asm.msr(0xc600, 1);
    gic_enable(&mut asm);
    asm
}

#[test]
fn fdt_header_magic_nodes_and_guest_ram_copy() {
    let machine = build_machine(TEST_RAM_MIB, 2);
    let fdt = machine.fdt();
    let header = parse_header(fdt).unwrap();
    assert_eq!(header.magic, 0xd00d_feed);
    assert_eq!(header.totalsize as usize, fdt.len());
    assert_eq!(header.version, 17);
    let text = String::from_utf8_lossy(fdt);
    for needle in [
        "apple,vmapple",
        "arm,gic-v3",
        "arm,gic-v3-its",
        "arm,armv8-timer",
        "arm,pl011",
        "pci-host-ecam-generic",
        "apple,vmapple-aux",
        "cpu@0",
        "cpu@1",
        "method",
        "hvc",
    ] {
        assert!(text.contains(needle), "missing FDT token {needle}");
    }
    let copy = read_bytes(machine.memory(), machine.fdt_pa(), fdt.len());
    assert_eq!(copy, fdt);
    let rebuilt = build_vmapple_fdt(&machine.config().platform, 2).unwrap();
    assert_eq!(rebuilt, fdt);
    assert_eq!(machine.initial_cpu_state().x[0], machine.fdt_pa());
}

fn timer_program() -> (Vec<u32>, Vec<u32>) {
    let handler = irq_handler(|h| {
        h.mov_imm32(22, 0);
        h.msr(CNTV_CTL_EL0, 22);
        h.msr(CNTP_CTL_EL0, 22);
    });
    let mut asm = main_with_fdt_check();
    asm.mov_imm32(2, 30);
    asm.msr(CNTV_TVAL_EL0, 2);
    asm.mov_imm32(2, 1);
    asm.msr(CNTV_CTL_EL0, 2);
    asm.daif_clr(2);
    asm.wfi();
    asm.mov_imm(1, RESULT_PA);
    asm.ldr64(2, 1, 0);
    asm.cmp_imm(2, 27);
    asm.bcond(COND_EQ, "ok");
    asm.mov_imm(1, RESULT_PA + 8);
    asm.mov_imm(2, 0xdead);
    asm.str64(2, 1, 0);
    asm.b("done");
    asm.label("ok");
    asm.mov_imm(1, RESULT_PA + 8);
    asm.mov_imm(2, 0x600d);
    asm.str64(2, 1, 0);
    asm.label("done");
    hvc_system_off(&mut asm);
    (asm.finish(), handler)
}

#[test]
fn interpreter_timer_irq_observes_machine() {
    let machine = build_machine(TEST_RAM_MIB, 1);
    let (main, handler) = timer_program();
    install_program(&machine, main, handler);
    let cpu = machine.initial_cpu_state();
    let (vm, outcome) = run_interpreter(machine, cpu, 2000);
    assert_eq!(outcome.reason, ExitReason::SystemOff);
    let memory = vm.platform().memory();
    assert_eq!(read_u64(memory, RESULT_PA), 27);
    assert_eq!(read_u64(memory, RESULT_PA + 8), 0x600d);
    assert_eq!(read_u32(memory, RESULT_PA + 16), 0xedfe_0dd0);
}

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
#[test]
fn jit_timer_irq_observes_machine() {
    let machine = build_machine(TEST_RAM_MIB, 1);
    let (main, handler) = timer_program();
    install_program(&machine, main, handler);
    let cpu = machine.initial_cpu_state();
    let (engine, outcome) = run_jit(machine, cpu, 2000);
    assert_eq!(outcome.reason, ExitReason::SystemOff);
    let memory = engine.platform().memory();
    assert_eq!(read_u64(memory, RESULT_PA), 27);
    assert_eq!(read_u64(memory, RESULT_PA + 8), 0x600d);
    assert_eq!(read_u32(memory, RESULT_PA + 16), 0xedfe_0dd0);
}

fn sgi_program() -> (Vec<u32>, Vec<u32>) {
    let handler = irq_handler(|_| {});
    let mut asm = main_with_fdt_check();
    asm.daif_clr(2);
    asm.mov_imm32(2, 0x0100_0001);
    asm.msr(ICC_SGI1R_EL1, 2);
    asm.nop();
    asm.mov_imm(1, RESULT_PA);
    asm.ldr64(2, 1, 0);
    asm.cmp_imm(2, 1);
    asm.bcond(COND_EQ, "ok");
    asm.mov_imm(1, RESULT_PA + 8);
    asm.mov_imm(2, 0xdead);
    asm.str64(2, 1, 0);
    asm.b("done");
    asm.label("ok");
    asm.mov_imm(1, RESULT_PA + 8);
    asm.mov_imm(2, 0x600d);
    asm.str64(2, 1, 0);
    asm.label("done");
    hvc_system_off(&mut asm);
    (asm.finish(), handler)
}

#[test]
fn interpreter_sgi_delivery_via_icc_sgi1r() {
    let machine = build_machine(TEST_RAM_MIB, 1);
    let (main, handler) = sgi_program();
    install_program(&machine, main, handler);
    let cpu = machine.initial_cpu_state();
    let (vm, outcome) = run_interpreter(machine, cpu, 500);
    assert_eq!(outcome.reason, ExitReason::SystemOff);
    assert_eq!(read_u64(vm.platform().memory(), RESULT_PA), 1);
    assert_eq!(read_u64(vm.platform().memory(), RESULT_PA + 8), 0x600d);
}

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
#[test]
fn jit_sgi_delivery_via_icc_sgi1r() {
    let machine = build_machine(TEST_RAM_MIB, 1);
    let (main, handler) = sgi_program();
    install_program(&machine, main, handler);
    let cpu = machine.initial_cpu_state();
    let (engine, outcome) = run_jit(machine, cpu, 500);
    assert_eq!(outcome.reason, ExitReason::SystemOff);
    assert_eq!(read_u64(engine.platform().memory(), RESULT_PA), 1);
    assert_eq!(read_u64(engine.platform().memory(), RESULT_PA + 8), 0x600d);
}

fn uart_program() -> (Vec<u32>, Vec<u32>) {
    let handler = irq_handler(|h| {
        h.mov_imm(21, UART_DR);
        h.ldr32(22, 21, 0);
        h.mov_imm(21, RESULT_PA + 16);
        h.str32(22, 21, 0);
    });
    let mut asm = main_with_fdt_check();
    asm.mov_imm(1, UART_BASE + 0x30);
    asm.mov_imm32(2, 0x301);
    asm.str32(2, 1, 0);
    asm.mov_imm(1, UART_IMSC);
    asm.mov_imm32(2, 0x10);
    asm.str32(2, 1, 0);
    for byte in *b"OK" {
        asm.mov_imm(1, UART_DR);
        asm.mov_imm32(2, u32::from(byte));
        asm.str32(2, 1, 0);
    }
    asm.daif_clr(2);
    asm.nop();
    asm.mov_imm(1, RESULT_PA);
    asm.ldr64(2, 1, 0);
    asm.cmp_imm(2, 33);
    asm.bcond(COND_EQ, "ok");
    asm.mov_imm(1, RESULT_PA + 8);
    asm.mov_imm(2, 0xdead);
    asm.str64(2, 1, 0);
    asm.b("done");
    asm.label("ok");
    asm.mov_imm(1, RESULT_PA + 8);
    asm.mov_imm(2, 0x600d);
    asm.str64(2, 1, 0);
    asm.label("done");
    hvc_system_off(&mut asm);
    (asm.finish(), handler)
}

#[test]
fn interpreter_pl011_tx_rx_spi33_irq() {
    let machine = build_machine(TEST_RAM_MIB, 1);
    let (main, handler) = uart_program();
    install_program(&machine, main, handler);
    machine.uart().receive_byte(b'R').unwrap();
    let cpu = machine.initial_cpu_state();
    let (vm, outcome) = run_interpreter(machine, cpu, 1000);
    assert_eq!(outcome.reason, ExitReason::SystemOff);
    assert_eq!(vm.platform().uart().tx_bytes().unwrap(), b"OK");
    let memory = vm.platform().memory();
    assert_eq!(read_u64(memory, RESULT_PA), 33);
    assert_eq!(read_u64(memory, RESULT_PA + 8), 0x600d);
    assert_eq!(read_u32(memory, RESULT_PA + 16), u32::from(b'R'));
}

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
#[test]
fn jit_pl011_tx_rx_spi33_irq() {
    let machine = build_machine(TEST_RAM_MIB, 1);
    let (main, handler) = uart_program();
    install_program(&machine, main, handler);
    machine.uart().receive_byte(b'R').unwrap();
    let cpu = machine.initial_cpu_state();
    let (engine, outcome) = run_jit(machine, cpu, 1000);
    assert_eq!(outcome.reason, ExitReason::SystemOff);
    assert_eq!(engine.platform().uart().tx_bytes().unwrap(), b"OK");
    let memory = engine.platform().memory();
    assert_eq!(read_u64(memory, RESULT_PA), 33);
    assert_eq!(read_u64(memory, RESULT_PA + 8), 0x600d);
    assert_eq!(read_u32(memory, RESULT_PA + 16), u32::from(b'R'));
}

#[test]
fn gic_mmio_register_contracts_and_id_registers() {
    let mut machine = build_machine(TEST_RAM_MIB, 2);
    assert_eq!(machine.read_u32(GICD_BASE + 0xffe8).unwrap(), 0x30);
    assert_eq!(machine.read_u32(GICR_BASE + 0xffe8).unwrap(), 0x30);
    assert_eq!(machine.read_u32(ITS_BASE + 0xffe8).unwrap(), 0x30);
    assert_ne!(machine.read_u32(GICD_BASE + 0xffd8).unwrap(), 0x30);
    let gicd_typer = machine.read_u32(GICD_BASE + 4).unwrap();
    assert_eq!(gicd_typer & 0x1f, 31);
    assert_ne!(gicd_typer & (1 << 17), 0);
    let typer0_lo = machine.read_u32(GICR_BASE + 8).unwrap();
    let typer0_hi = machine.read_u32(GICR_BASE + 12).unwrap();
    assert_ne!(typer0_lo & (1 << 0), 0);
    assert_eq!(typer0_lo & (1 << 4), 0);
    assert_eq!(typer0_hi, 0);
    let typer1_lo = machine.read_u32(GICR_BASE + 0x2_0008).unwrap();
    let typer1_hi = machine.read_u32(GICR_BASE + 0x2_000c).unwrap();
    assert_ne!(typer1_lo & (1 << 4), 0);
    assert_eq!(typer1_hi, 1);
    machine.write_u32(GICR0_WAKER, 0).unwrap();
    assert_eq!(machine.read_u32(GICR0_WAKER).unwrap(), 0);
    machine.write_u32(GICR0_WAKER, 2).unwrap();
    assert_eq!(machine.read_u32(GICR0_WAKER).unwrap(), 6);
    machine.write_u64(GICD_BASE + 0x6108, 1).unwrap();
    assert_eq!(machine.read_u64(GICD_BASE + 0x6108).unwrap(), 1);
    machine.write_u64(GICD_BASE + 0x6008, 0xffff).unwrap();
    assert_eq!(machine.read_u64(GICD_BASE + 0x6008).unwrap(), 0);
    machine
        .gic()
        .set_irq(GicV3IrqKind::Spi, 33, None, true)
        .unwrap();
    let mut buf = [0u8; 4];
    let status = machine.read(Gpa(GICD_BASE + 0x204), &mut buf).unwrap();
    assert_eq!(status, fyrun_types::BusAccessResult::Handled);
    assert_ne!(u32::from_le_bytes(buf) & 2, 0);
}
