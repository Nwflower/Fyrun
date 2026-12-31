use crate::common::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;
use vmm_arm64_exec::platform::Arm64Machine;
use vmm_arm64_exec::{ExitReason, GicV3InterruptSink, GicV3IrqKind, Interpreter, TranslationMode};
use vmm_contracts::{Gpa, GuestMemory, VmStateCodec};

const ICC_AP1R0_EL1: u16 = 0xC648;
const ICC_DIR_EL1: u16 = 0xC659;
const LPI_CONFIG_PA: u64 = DATA_PA + 0x1000;
const DEV_TBL_PA: u64 = DATA_PA + 0x4000;
const COLL_TBL_PA: u64 = DATA_PA + 0x5000;
const ITT_PA: u64 = DATA_PA + 0x6000;
const CMD_Q_PA: u64 = DATA_PA + 0x2000;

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
    machine.write_u32(frame + 0x1_0100, 0xffff_ffff).unwrap();
    machine.gic().sysreg_write(vcpu, ICC_PMR_EL1, 0xf8).unwrap();
    machine
        .gic()
        .sysreg_write(vcpu, ICC_IGRPEN1_EL1, 1)
        .unwrap();
}

fn gic_enable_asm(asm: &mut Asm) {
    asm.mov_imm(1, GICD_CTLR);
    asm.mov_imm32(2, 0x32);
    asm.str32(2, 1, 0);
    asm.mov_imm(1, GICD_BASE + 0x84);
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

#[test]
fn gic_irouter_routes_uart_spi33_to_vcpu1_and_gicr_priority_byte_access() {
    let mut machine = build_machine(TEST_RAM_MIB, 2);
    gic_host_enable_vcpu(&mut machine, 0);
    gic_host_enable_vcpu(&mut machine, 1);
    machine.write_u32(UART_BASE + 0x30, 0x301).unwrap();
    machine.write_u32(UART_IMSC, 0x10).unwrap();
    machine.write_u64(GICD_BASE + 0x6108, 1).unwrap();
    assert_eq!(machine.read_u64(GICD_BASE + 0x6108).unwrap(), 1);
    machine.uart().receive_byte(b'U').unwrap();
    assert_eq!(machine.gic().pending_irq(0).unwrap(), None);
    assert_eq!(machine.gic().pending_irq(1).unwrap(), Some(33));
    machine.write_u8(GICR_BASE + 0x1_041b, 0x50).unwrap();
    assert_eq!(machine.read_u8(GICR_BASE + 0x1_041b).unwrap(), 0x50);
    assert_eq!(machine.read_u32(GICR_BASE + 0x1_0418).unwrap() >> 24, 0x50);

    let mut asm = Asm::new();
    asm.mrs(21, ICC_IAR1_EL1);
    store_result(&mut asm, 21, 0);
    hvc_system_off(&mut asm);
    write_words(machine.memory(), ENTRY_PA, &asm.finish());
    let cpu = machine.initial_cpu_state();
    let mut vm = Interpreter::new(
        vmm_arm64_exec::default_macos_config(),
        TranslationMode::SoftTlb,
        machine,
        1,
    )
    .unwrap();
    vm.replace_state(cpu).unwrap();
    let outcome = vm.run(200).unwrap();
    assert_eq!(outcome.reason, ExitReason::SystemOff);
    assert_eq!(read_u64(vm.platform().memory(), RESULT_PA), 33);
}

#[test]
fn gic_eoimode1_priority_drop_group0_filter_and_bpr1_reset() {
    let mut machine = build_machine(TEST_RAM_MIB, 1);
    gic_host_enable_vcpu(&mut machine, 0);
    machine.write_u32(GICD_BASE + 0x420, 0x8080_8080).unwrap();
    assert_eq!(machine.gic().sysreg_read(0, ICC_BPR1_EL1).unwrap(), Some(3));
    machine
        .gic()
        .set_irq(GicV3IrqKind::Spi, 33, None, true)
        .unwrap();
    machine
        .gic()
        .set_irq(GicV3IrqKind::Spi, 34, None, true)
        .unwrap();
    assert_eq!(machine.gic().pending_irq(0).unwrap(), Some(33));
    machine.gic().sysreg_write(0, ICC_CTLR_EL1, 0x2).unwrap();
    let first = machine.gic().sysreg_read(0, ICC_IAR1_EL1).unwrap().unwrap();
    assert_eq!(first, 33);
    let apr = machine
        .gic()
        .sysreg_read(0, ICC_AP1R0_EL1)
        .unwrap()
        .unwrap();
    assert_ne!(apr & (1 << 16), 0);
    machine.gic().sysreg_write(0, ICC_EOIR1_EL1, first).unwrap();
    let apr = machine
        .gic()
        .sysreg_read(0, ICC_AP1R0_EL1)
        .unwrap()
        .unwrap();
    assert_eq!(apr & (1 << 16), 0);
    assert_ne!(machine.read_u32(GICD_BASE + 0x304).unwrap() & 2, 0);
    let second = machine.gic().sysreg_read(0, ICC_IAR1_EL1).unwrap().unwrap();
    assert_eq!(second, 34);
    machine.gic().sysreg_write(0, ICC_DIR_EL1, 33).unwrap();
    assert_eq!(machine.read_u32(GICD_BASE + 0x304).unwrap() & 2, 0);
    machine.gic().sysreg_write(0, ICC_EOIR1_EL1, 34).unwrap();
    machine.gic().sysreg_write(0, ICC_DIR_EL1, 34).unwrap();
    machine
        .gic()
        .set_irq(GicV3IrqKind::Spi, 34, None, false)
        .unwrap();
    machine.write_u32(GICD_BASE + 0x84, 0xffff_fffd).unwrap();
    assert_eq!(machine.gic().pending_irq(0).unwrap(), None);
    assert_eq!(
        machine.gic().sysreg_read(0, ICC_IAR1_EL1).unwrap().unwrap(),
        1023
    );
    machine.write_u32(GICD_BASE + 0x84, 0xffff_ffff).unwrap();
    assert_eq!(machine.gic().pending_irq(0).unwrap(), Some(33));
}

#[test]
fn icc_sgi1r_targets_aff1_vcpu16() {
    let mut machine = build_machine(TEST_RAM_MIB, 17);
    gic_host_enable_vcpu(&mut machine, 0);
    gic_host_enable_vcpu(&mut machine, 16);
    assert_eq!(
        machine.read_u32(GICR_BASE + 16 * 0x2_0000 + 0xc).unwrap(),
        0x100
    );
    machine
        .gic()
        .sysreg_write(0, ICC_SGI1R_EL1, 0x0001_0001)
        .unwrap();
    assert_eq!(machine.gic().pending_irq(0).unwrap(), None);
    assert_eq!(machine.gic().pending_irq(16).unwrap(), Some(0));
}

#[test]
fn its_device_event_keying_collections_lpi_bounds_and_pending_table() {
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
    for vcpu in 0..2u64 {
        let frame = GICR_BASE + vcpu * 0x2_0000;
        machine
            .write_u64(frame + 0x70, LPI_CONFIG_PA | 0xf)
            .unwrap();
        machine.write_u64(frame + 0x78, DATA_PA).unwrap();
    }
    machine.write_u32(ITS_CTLR, 1).unwrap();
    machine.map_msi_event(0x30, 0, 8192, 0).unwrap();
    machine.map_msi_event(0x31, 0, 8193, 1).unwrap();
    assert!(machine.map_msi_event(0x32, 0, 65536, 0).is_err());
    assert!(machine.map_msi_event(0x32, 0, 8191, 0).is_err());
    machine.gic().deliver_msi(0x30, 0).unwrap();
    assert_eq!(machine.gic().pending_irq(0).unwrap(), Some(8192));
    assert_eq!(machine.gic().pending_irq(1).unwrap(), None);
    machine.gic().deliver_msi(0x31, 0).unwrap();
    assert_eq!(machine.gic().pending_irq(0).unwrap(), Some(8192));
    assert_eq!(machine.gic().pending_irq(1).unwrap(), Some(8193));
    let pend_byte = DATA_PA + 8192 / 8;
    assert_eq!(read_u8(machine.memory(), pend_byte), 0x03);
    assert_eq!(machine.gic().acknowledge(0).unwrap(), 8192);
    assert_eq!(read_u8(machine.memory(), pend_byte), 0x02);
    assert_eq!(machine.gic().acknowledge(1).unwrap(), 8193);
    assert_eq!(read_u8(machine.memory(), pend_byte), 0x00);

    machine.write_u32(ITS_CTLR, 0).unwrap();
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
        [(devid << 32) | 0x0a, 65536u64 << 32, 0, 0],
        [0x0c, 0, 0, 0],
        [0x05, 0, 0, 0],
    ];
    let mut cmds = Vec::new();
    for packet in packets {
        for word in packet {
            cmds.extend_from_slice(&word.to_le_bytes());
        }
    }
    machine.memory().write_gpa(Gpa(CMD_Q_PA), &cmds).unwrap();
    machine.write_u64(ITS_CBASER, CMD_Q_PA | (1 << 63)).unwrap();
    machine.write_u64(ITS_CWRITER, 5 * 32).unwrap();
    machine.write_u32(ITS_CTLR, 1).unwrap();
    assert_ne!(machine.read_u64(ITS_CREADR).unwrap() & 1, 0);
}

#[test]
fn vmstate_preserves_software_pended_ppi27_across_timer_restore() {
    let mut machine = build_machine(TEST_RAM_MIB, 1);
    gic_host_enable_vcpu(&mut machine, 0);
    machine.timer().write_sysreg(0, CNTV_CTL_EL0, 0).unwrap();
    machine.advance_time(1000).unwrap();
    machine.write_u32(GICR_BASE + 0x1_0200, 1 << 27).unwrap();
    assert_eq!(machine.gic().pending_irq(0).unwrap(), Some(27));
    let cpu = machine.initial_cpu_state();
    let snapshot = machine.save_vmstate(&cpu).unwrap();
    machine.advance_time(24_000_000).unwrap();
    assert_eq!(machine.gic().pending_irq(0).unwrap(), Some(27));
    let restored = machine.restore_vmstate(&snapshot).unwrap();
    assert_eq!(restored, cpu);
    assert_eq!(machine.gic().pending_irq(0).unwrap(), Some(27));
    assert_eq!(machine.save_vmstate(&restored).unwrap(), snapshot);
}

#[test]
fn gic_snapshot_rejects_corrupt_its_fields() {
    let mut machine = build_machine(TEST_RAM_MIB, 1);
    machine.write_u32(ITS_CTLR, 1).unwrap();
    machine.map_msi_event(0, 0, 8192, 0).unwrap();
    machine.gic().deliver_msi(0, 0).unwrap();
    let gic = machine.gic();
    let mut bytes = Vec::new();
    gic.save_to(&mut bytes).unwrap();
    let mut slice = bytes.as_slice();
    assert!(gic.load_from(2, &mut slice).is_ok());

    let mut bad = bytes.clone();
    bad[0..4].copy_from_slice(&1u32.to_le_bytes());
    let mut slice = bad.as_slice();
    assert!(gic.load_from(2, &mut slice).is_err());

    let mut bad = bytes.clone();
    bad[10732..10736].copy_from_slice(&16u32.to_le_bytes());
    let mut slice = bad.as_slice();
    assert!(gic.load_from(2, &mut slice).is_err());

    let mut bad = bytes.clone();
    bad[10736..10744].copy_from_slice(&1u64.to_le_bytes());
    let mut slice = bad.as_slice();
    assert!(gic.load_from(2, &mut slice).is_err());

    let mut bad = bytes.clone();
    bad[10766..10768].copy_from_slice(&1u16.to_le_bytes());
    let mut slice = bad.as_slice();
    assert!(gic.load_from(2, &mut slice).is_err());

    let mut bad = bytes.clone();
    let len = bad.len();
    bad[len - 10..len - 6].copy_from_slice(&65536u32.to_le_bytes());
    let mut slice = bad.as_slice();
    assert!(gic.load_from(2, &mut slice).is_err());
}

fn async_irq_program() -> (Vec<u32>, Vec<u32>) {
    let mut handler = Asm::new();
    handler.mov_imm(0, 0x8400_0008);
    handler.hvc(0);
    handler.label("halt");
    handler.b("halt");
    let mut asm = Asm::new();
    asm.mov_imm(1, VECTOR_PA);
    asm.msr(0xc600, 1);
    gic_enable_asm(&mut asm);
    asm.daif_clr(2);
    asm.mov_imm(3, 0);
    asm.label("loop");
    asm.add_imm(3, 3, 1);
    asm.mov_imm(1, RESULT_PA);
    asm.str64(3, 1, 8);
    asm.b("loop");
    (asm.finish(), handler.finish())
}

fn spawn_irq_injector(
    gic: Arc<vmm_arm64_exec::GicV3>,
    memory: Arc<vmm_core::memory::GuestMemoryManager>,
) -> (Arc<AtomicBool>, thread::JoinHandle<()>) {
    let done = Arc::new(AtomicBool::new(false));
    let done_thread = done.clone();
    let handle = thread::spawn(move || {
        while !done_thread.load(Ordering::Relaxed) {
            if read_u64(&memory, RESULT_PA + 8) >= 1000 {
                gic.set_irq(GicV3IrqKind::Spi, 33, None, true).unwrap();
                return;
            }
            thread::sleep(Duration::from_micros(50));
        }
    });
    (done, handle)
}

const ASYNC_BUDGET: u64 = 20_000_000;

#[test]
fn interpreter_async_irq_exits_chained_loop_promptly() {
    let machine = build_machine(TEST_RAM_MIB, 1);
    let (main, handler) = async_irq_program();
    write_words(machine.memory(), ENTRY_PA, &main);
    write_words(machine.memory(), VECTOR_PA, &vector_table(&handler));
    let gic = machine.gic().clone();
    let memory = machine.memory().clone();
    let cpu = machine.initial_cpu_state();
    let (done, handle) = spawn_irq_injector(gic, memory);
    let (_vm, outcome) = run_interpreter(machine, cpu, ASYNC_BUDGET);
    done.store(true, Ordering::Relaxed);
    handle.join().unwrap();
    assert_eq!(outcome.reason, ExitReason::SystemOff);
    assert!(
        outcome.retired < ASYNC_BUDGET / 2,
        "retired {}",
        outcome.retired
    );
}

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
#[test]
fn jit_inline_irq_guard_exits_chained_loop_promptly() {
    let machine = build_machine(TEST_RAM_MIB, 1);
    let (main, handler) = async_irq_program();
    write_words(machine.memory(), ENTRY_PA, &main);
    write_words(machine.memory(), VECTOR_PA, &vector_table(&handler));
    let gic = machine.gic().clone();
    let memory = machine.memory().clone();
    let cpu = machine.initial_cpu_state();
    let (done, handle) = spawn_irq_injector(gic, memory);
    let (engine, outcome) = run_jit(machine, cpu, ASYNC_BUDGET);
    done.store(true, Ordering::Relaxed);
    handle.join().unwrap();
    assert_eq!(outcome.reason, ExitReason::SystemOff);
    assert!(
        outcome.retired < ASYNC_BUDGET / 2,
        "retired {}",
        outcome.retired
    );
    assert!(
        engine.stats().chained_transitions > 0,
        "native loop did not chain before injection"
    );
}
