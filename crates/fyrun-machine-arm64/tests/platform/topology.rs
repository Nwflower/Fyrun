use crate::common::fdt::parse_fdt;
use crate::common::*;
use fyrun_arm64::{ExitReason, GicV3InterruptSink, GicV3IrqKind, Platform};
use fyrun_machine_arm64::platform::{Arm64Machine, pci_intx_gsi};
use std::sync::Arc;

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

fn gic_host_enable(machine: &mut Arm64Machine) {
    gic_host_enable_vcpu(machine, 0);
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
fn pl031_future_alarm_fires_on_advance_time_and_wfi_deadline() {
    let mut machine = build_machine(TEST_RAM_MIB, 1);
    gic_host_enable(&mut machine);
    machine.write_u32(RTC_BASE + 0x08, 1000).unwrap();
    machine.write_u32(RTC_BASE + 0x04, 1001).unwrap();
    machine.write_u32(RTC_IMSC, 1).unwrap();
    assert_eq!(machine.gic().pending_irq(0).unwrap(), None);
    assert!(Platform::wfi(&mut machine, 0).unwrap());
    assert_eq!(machine.timer().now().unwrap(), 24_000_000);
    assert_eq!(machine.read_u32(RTC_DR).unwrap(), 1001);
    assert_ne!(machine.read_u32(RTC_RIS).unwrap() & 1, 0);
    assert_eq!(machine.gic().pending_irq(0).unwrap(), Some(34));

    let mut machine = build_machine(TEST_RAM_MIB, 1);
    gic_host_enable(&mut machine);
    machine.write_u32(RTC_BASE + 0x08, 1000).unwrap();
    machine.write_u32(RTC_BASE + 0x04, 1001).unwrap();
    machine.write_u32(RTC_IMSC, 1).unwrap();
    machine.advance_time(24_000_000).unwrap();
    assert_eq!(machine.read_u32(RTC_DR).unwrap(), 1001);
    assert_ne!(machine.read_u32(RTC_RIS).unwrap() & 1, 0);
    assert_eq!(machine.gic().pending_irq(0).unwrap(), Some(34));
}

#[test]
fn fdt_structural_topology_gic_its_and_pci_interrupt_map() {
    let machine = build_machine(TEST_RAM_MIB, 2);
    let root = parse_fdt(machine.fdt());
    assert_eq!(root.string("model"), Some("Apple VMApple (FyRun)"));
    let compat = root.props.get("compatible").unwrap();
    assert!(
        compat
            .windows(b"apple,vmapple".len())
            .any(|w| w == b"apple,vmapple")
    );
    let chosen = root.find("chosen").unwrap();
    assert_eq!(chosen.string("stdout-path"), Some("/pl011@9000000"));
    let intc = root.find("intc@8000000").unwrap();
    assert_eq!(intc.cells("#interrupt-cells"), Some(vec![3]));
    assert_eq!(intc.cells("#address-cells"), Some(vec![2]));
    assert_eq!(intc.cells("#size-cells"), Some(vec![2]));
    assert_eq!(intc.props.get("ranges").map(Vec::len), Some(0));
    let gic_phandle = intc.cells("phandle").unwrap()[0];
    assert_eq!(root.cells("interrupt-parent"), Some(vec![gic_phandle]));
    let its = intc.find("its@8080000").unwrap();
    let its_phandle = its.cells("phandle").unwrap()[0];
    assert_eq!(
        its.cells("reg"),
        Some(vec![0, ITS_BASE as u32, 0, 0x2_0000])
    );
    let pci = root.find("pci@3f000000").unwrap();
    assert_eq!(pci.cells("#address-cells"), Some(vec![3]));
    assert_eq!(pci.cells("#size-cells"), Some(vec![2]));
    assert_eq!(pci.cells("#interrupt-cells"), Some(vec![1]));
    assert_eq!(pci.cells("interrupt-map-mask"), Some(vec![0xf800, 0, 0, 7]));
    let map = pci.cells("interrupt-map").unwrap();
    assert_eq!(map.len(), 32 * 4 * 10);
    let blk = (6 * 4) * 10;
    assert_eq!(
        &map[blk..blk + 10],
        &[
            6u32 << 11,
            0,
            0,
            1,
            gic_phandle,
            0,
            0,
            0,
            pci_intx_gsi(6, 0),
            4
        ]
    );
    let wlan = (0x1c * 4 + 2) * 10;
    assert_eq!(
        &map[wlan..wlan + 10],
        &[
            0x1cu32 << 11,
            0,
            0,
            3,
            gic_phandle,
            0,
            0,
            0,
            pci_intx_gsi(0x1c, 2),
            4
        ]
    );
    assert_eq!(
        pci.cells("msi-map"),
        Some(vec![0, its_phandle, 0, 0x1_0000])
    );
    assert_eq!(pci.cells("msi-parent"), Some(vec![its_phandle]));
}

#[test]
fn external_interrupt_controller_preserves_intx_and_owns_only_spis() {
    use fyrun_machine_arm64::gic::{GicV2m, SpiSignal};
    use fyrun_machine_arm64::platform::{Arm64MachineBackends, FdtChosen};
    use fyrun_machine_arm64::smp::VcpuWake;
    use std::sync::mpsc;
    let mut machine = Arm64Machine::new_with_backends(
        Arm64MachineConfig::new(RAM_BASE, 16 << 20),
        Arm64MachineBackends {
            chosen: FdtChosen {
                no_its: true,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap();
    let root = parse_fdt(machine.fdt());
    assert!(
        root.find("intc@8000000")
            .unwrap()
            .find("its@8080000")
            .is_none()
    );
    let pci = root.find("pci@3f000000").unwrap();
    assert_eq!(pci.cells("interrupt-map").unwrap().len(), 32 * 4 * 10);
    for name in ["msi-map", "msi-parent"] {
        assert!(!pci.props.contains_key(name));
    }

    gic_host_enable(&mut machine);
    let gic = machine.gic();
    let frame = GicV2m::new(gic, VcpuWake::shared(), false).unwrap();
    let (tx, rx) = mpsc::channel();
    gic.set_spi_sink(Box::new(move |i, s| tx.send((i, s)).unwrap()))
        .unwrap();
    assert!(gic.set_spi_sink(Box::new(|_, _| {})).is_err());
    let spi = GicV3IrqKind::Spi;
    assert!(gic.set_irq(spi, 31, None, true).is_err());
    assert!(gic.set_irq(spi, 1020, None, true).is_err());
    assert!(gic.set_irq(spi, 34, Some(64), true).is_err());
    gic.set_irq(spi, 34, None, true).unwrap();
    assert_eq!(gic.pending_irq(0).unwrap(), None);
    gic.set_irq(spi, 34, None, false).unwrap();
    for id in [159, 160, 160, 287, 288] {
        frame.trigger_spi(id).unwrap();
    }
    gic.set_irq(GicV3IrqKind::Ppi, 27, Some(0), true).unwrap();
    assert_eq!(gic.pending_irq(0).unwrap(), Some(27));
    assert_eq!(
        rx.try_iter().collect::<Vec<_>>(),
        [
            (2, SpiSignal::Level(true)),
            (2, SpiSignal::Level(false)),
            (128, SpiSignal::Pulse),
            (128, SpiSignal::Pulse),
            (255, SpiSignal::Pulse)
        ]
    );
}

#[test]
fn external_device_clock_can_return_to_deterministic_time() {
    let m = build_machine(TEST_RAM_MIB, 1);
    let timer = m.timer();
    timer.advance(42).unwrap();
    timer.set_realtime(true).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2));
    timer.set_realtime(false).unwrap();
    let stopped = timer.now().unwrap();
    assert!(stopped > 42);
    timer.advance(7).unwrap();
    assert_eq!(timer.now().unwrap(), stopped + 7);
}

#[test]
fn arm64_machine_drop_releases_memory_gic_and_bus() {
    let machine = build_machine(TEST_RAM_MIB, 1);
    let memory = Arc::downgrade(machine.memory());
    let gic = Arc::downgrade(machine.gic());
    let bus = Arc::downgrade(machine.bus());
    drop(machine);
    assert!(memory.upgrade().is_none());
    assert!(gic.upgrade().is_none());
    assert!(bus.upgrade().is_none());
}

#[test]
fn pci_bar_relocation_conflict_rolls_back_atomically() {
    let mut machine = build_machine(TEST_RAM_MIB, 1);
    machine.write_u32(ecam(0x0a, 0, 0x10), 0x5020_0000).unwrap();
    machine.write_u16(ecam(0x0a, 0, 0x04), 0x0006).unwrap();
    machine.write_u32(ecam(0x06, 0, 0x10), 0x5010_0000).unwrap();
    machine.write_u16(ecam(0x06, 0, 0x04), 0x0006).unwrap();
    assert!(machine.read_u32(0x5010_0000).is_ok());
    assert!(machine.write_u32(ecam(0x06, 0, 0x10), 0x5020_0000).is_err());
    assert_eq!(
        machine.read_u32(ecam(0x06, 0, 0x10)).unwrap() & !0x7fff,
        0x5010_0000
    );
    assert_eq!(
        machine.read_u32(ecam(0x0a, 0, 0x10)).unwrap() & !0x3fff,
        0x5020_0000
    );
    assert!(machine.read_u32(0x5010_0000).is_ok());
}

#[test]
fn pci_config_and_bar_restore_consistently_on_fresh_machine() {
    let mut machine = build_machine(TEST_RAM_MIB, 1);
    machine.write_u32(ecam(0x06, 0, 0x10), 0x5010_0000).unwrap();
    machine.write_u16(ecam(0x06, 0, 0x04), 0x0006).unwrap();
    machine.write_u16(ecam(0x06, 0, 0x42), 0x8000).unwrap();
    let cpu = machine.initial_cpu_state();
    let snapshot = machine.save_vmstate(&cpu).unwrap();
    let mut fresh = build_machine(TEST_RAM_MIB, 1);
    let restored = fresh.restore_vmstate(&snapshot).unwrap();
    assert_eq!(restored, cpu);
    assert_eq!(
        fresh.read_u32(ecam(0x06, 0, 0x10)).unwrap() & !0x7fff,
        0x5010_0000
    );
    assert_eq!(fresh.read_u16(ecam(0x06, 0, 0x04)).unwrap() & 6, 6);
    assert!(fresh.read_u32(0x5010_0000).is_ok());
    assert_eq!(fresh.save_vmstate(&restored).unwrap(), snapshot);
}

#[test]
fn psci_cpu_suspend_and_affinity_info_strict_validation() {
    let machine = build_machine(TEST_RAM_MIB, 2);
    let mut asm = Asm::new();
    asm.mov_imm(0, 0xC400_0001);
    asm.mov_imm(1, 1 << 17);
    asm.hvc(0);
    store_result(&mut asm, 0, 0);
    asm.mov_imm(0, 0xC400_0004);
    asm.mov_imm(1, 0);
    asm.mov_imm(2, 1);
    asm.hvc(0);
    store_result(&mut asm, 0, 1);
    asm.mov_imm(0, 0xC400_0004);
    asm.mov_imm(1, 0x100);
    asm.mov_imm(2, 0);
    asm.hvc(0);
    store_result(&mut asm, 0, 2);
    hvc_system_off(&mut asm);
    write_words(machine.memory(), ENTRY_PA, &asm.finish());
    let cpu = machine.initial_cpu_state();
    let (vm, outcome) = run_interpreter(machine, cpu, 200);
    assert_eq!(outcome.reason, ExitReason::SystemOff);
    let memory = vm.platform().memory();
    for index in 0..3u64 {
        assert_eq!(read_u64(memory, RESULT_PA + index * 8), u64::MAX - 1);
    }

    let machine = build_machine(TEST_RAM_MIB, 2);
    let mut asm = Asm::new();
    asm.mov_imm(0, 0xC400_0001);
    asm.mov_imm(1, 0);
    asm.hvc(0);
    hvc_system_off(&mut asm);
    write_words(machine.memory(), ENTRY_PA, &asm.finish());
    let cpu = machine.initial_cpu_state();
    let (vm, outcome) = run_interpreter(machine, cpu, 50);
    assert_eq!(outcome.reason, ExitReason::Wfi);
    assert_eq!(vm.state().x[0], 0);
}

#[test]
fn unified_mpidr_topology_across_fdt_gic_and_psci() {
    let mut machine = build_machine(TEST_RAM_MIB, 17);
    let root = parse_fdt(machine.fdt());
    assert_eq!(
        root.find("cpu@100").unwrap().cells("reg"),
        Some(vec![0x100])
    );
    assert_eq!(root.find("cpu@f").unwrap().cells("reg"), Some(vec![0xf]));
    assert_eq!(
        machine.read_u32(GICR_BASE + 16 * 0x2_0000 + 0xc).unwrap(),
        0x100
    );
    gic_host_enable_vcpu(&mut machine, 0);
    gic_host_enable_vcpu(&mut machine, 16);
    machine.write_u64(GICD_BASE + 0x6108, 0x100).unwrap();
    assert_eq!(machine.read_u64(GICD_BASE + 0x6108).unwrap(), 0x100);
    machine
        .gic()
        .set_irq(GicV3IrqKind::Spi, 33, None, true)
        .unwrap();
    assert_eq!(machine.gic().pending_irq(0).unwrap(), None);
    assert_eq!(machine.gic().pending_irq(16).unwrap(), Some(33));

    let mut asm = Asm::new();
    asm.mov_imm(0, 0xC400_0003);
    asm.mov_imm(1, 0x100);
    asm.mov_imm(2, RAM_BASE + 0x5000);
    asm.mov_imm(3, 0x55);
    asm.hvc(0);
    store_result(&mut asm, 0, 0);
    asm.mov_imm(0, 0xC400_0003);
    asm.mov_imm(1, 0x10);
    asm.mov_imm(2, RAM_BASE + 0x5000);
    asm.mov_imm(3, 0x55);
    asm.hvc(0);
    store_result(&mut asm, 0, 1);
    asm.mov_imm(0, 0xC400_0004);
    asm.mov_imm(1, 0x100);
    asm.mov_imm(2, 0);
    asm.hvc(0);
    store_result(&mut asm, 0, 2);
    hvc_system_off(&mut asm);
    write_words(machine.memory(), ENTRY_PA, &asm.finish());
    let cpu = machine.initial_cpu_state();
    let (vm, outcome) = run_interpreter(machine, cpu, 400);
    assert_eq!(outcome.reason, ExitReason::SystemOff);
    let memory = vm.platform().memory();
    assert_eq!(read_u64(memory, RESULT_PA), 0);
    assert_eq!(read_u64(memory, RESULT_PA + 8), u64::MAX - 1);
    assert_eq!(read_u64(memory, RESULT_PA + 16), 0);
    assert_eq!(vm.platform().psci().power_state(16).unwrap(), Some(0));
}

#[test]
fn psci_cpu_suspend_rejects_powerdown_and_reserved_state() {
    let machine = build_machine(TEST_RAM_MIB, 1);
    let mut asm = Asm::new();
    asm.mov_imm(0, 0xC400_0001);
    asm.mov_imm(1, 0x1_0000);
    asm.mov_imm(2, 3);
    asm.hvc(0);
    store_result(&mut asm, 0, 0);
    asm.mov_imm(0, 0xC400_0001);
    asm.mov_imm(1, 1);
    asm.mov_imm(2, 3);
    asm.hvc(0);
    store_result(&mut asm, 0, 1);
    hvc_system_off(&mut asm);
    write_words(machine.memory(), ENTRY_PA, &asm.finish());
    let cpu = machine.initial_cpu_state();
    let (vm, outcome) = run_interpreter(machine, cpu, 200);
    assert_eq!(outcome.reason, ExitReason::SystemOff);
    let memory = vm.platform().memory();
    assert_eq!(read_u64(memory, RESULT_PA), u64::MAX - 1);
    assert_eq!(read_u64(memory, RESULT_PA + 8), u64::MAX - 1);
}

#[test]
fn psci_valid_cpu_suspend_wakes_from_wfi_on_timer() {
    let machine = build_machine(TEST_RAM_MIB, 1);
    let mut asm = Asm::new();
    gic_enable_asm(&mut asm);
    asm.mov_imm32(2, 30);
    asm.msr(CNTV_TVAL_EL0, 2);
    asm.mov_imm32(2, 1);
    asm.msr(CNTV_CTL_EL0, 2);
    asm.mov_imm(0, 0xC400_0001);
    asm.mov_imm(1, 0);
    asm.hvc(0);
    store_result(&mut asm, 0, 0);
    hvc_system_off(&mut asm);
    write_words(machine.memory(), ENTRY_PA, &asm.finish());
    let cpu = machine.initial_cpu_state();
    let (vm, outcome) = run_interpreter(machine, cpu, 2000);
    assert_eq!(outcome.reason, ExitReason::SystemOff);
    assert_eq!(read_u64(vm.platform().memory(), RESULT_PA), 0);
    assert_eq!(vm.platform().timer().now().unwrap(), 30);
}
