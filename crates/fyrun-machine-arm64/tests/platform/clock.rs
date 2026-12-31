//! Retirement time at SMP slice boundaries, including guest-visible FIQ delivery.
#![deny(unsafe_code)]
use crate::common::*;
use fyrun_arm64::{CpuState, ExitReason};
use fyrun_machine_arm64::gic::sysreg::{ICC_IAR0_EL1, ICC_IGRPEN0_EL1};
use fyrun_machine_arm64::{Arm64Machine, Arm64SmpRunner, SmpEngineKind};
use fyrun_types::VmStateCodec;
use std::time::{Duration, Instant};

const CNTVCT: u16 = 0xdf02;

fn timer_guest(kind: SmpEngineKind, wfi: bool) -> (CpuState, ExitReason, u64) {
    let mut m = build_machine(TEST_RAM_MIB, 1);
    m.write_u32(GICD_CTLR, 3).unwrap();
    m.write_u32(GICR0_WAKER, 0).unwrap();
    m.write_u32(GICR0_IGROUPR0, !(1 << 27)).unwrap();
    m.write_u32(GICR0_ISENABLER0, 1 << 27).unwrap();
    for (id, value) in [(ICC_PMR_EL1, 0xff), (ICC_IGRPEN0_EL1, 1)] {
        assert!(m.gic().sysreg_write(0, id, value).unwrap());
    }
    let deadline = if wfi { 24_000_000_000 } else { 8 };
    let mut cpu = m.initial_cpu_state();
    cpu.sys.vbar_el1 = VECTOR_PA;
    cpu.pstate.daif = 14;
    let mut main = Asm::new();
    main.mov_imm(1, deadline);
    main.msr(CNTV_CVAL_EL0, 1);
    main.mov_imm(1, 1);
    main.msr(CNTV_CTL_EL0, 1);
    if wfi {
        main.wfi();
        main.emit(0);
    } else {
        main.label("poll");
        main.mov_reg(2, 3);
        main.mrs(3, CNTVCT);
        main.cmp_reg(3, 2);
        main.bcond(2, "poll"); // HS: counter did not regress
        main.emit(0);
    }
    write_words(m.memory(), cpu.pc, &main.finish());
    let mut fiq = Asm::new();
    fiq.mrs(4, ICC_IAR0_EL1);
    fiq.mrs(5, CNTVCT);
    hvc_system_off(&mut fiq);
    write_words(m.memory(), VECTOR_PA + 0x300, &fiq.finish());
    let runner = Arm64SmpRunner::new(&m, kind).with_slice_budget(64);
    let run = runner.run(cpu, 1024).unwrap();
    let out = &run.vcpus[0];
    assert_eq!(out.reason, ExitReason::SystemOff);
    assert_eq!(out.state.x[4..=5], [27, deadline]);
    if wfi {
        assert!(out.retired < 32);
    } else {
        assert_eq!(out.state.x[3], deadline - 1);
    }
    (out.state.clone(), out.reason, out.retired)
}

#[test]
fn polling_reaches_group_zero_fiq_without_wfi() {
    let interpreter = timer_guest(SmpEngineKind::Interpreter, false);
    assert_eq!(interpreter, timer_guest(SmpEngineKind::Jit, false));
}

#[test]
fn distant_wfi_deadline_skips_idle_instructions() {
    assert_eq!(
        timer_guest(SmpEngineKind::Interpreter, true),
        timer_guest(SmpEngineKind::Jit, true)
    );
}

fn spin(count: u16) -> Arm64Machine {
    let m = build_machine(TEST_RAM_MIB, count);
    let mut code = Asm::new();
    code.label("spin");
    code.mrs(1, CNTVCT);
    code.b("spin");
    write_words(m.memory(), m.initial_cpu_state().pc, &code.finish());
    m
}

fn retire(m: &Arm64Machine, budget: u64) -> CpuState {
    let run = Arm64SmpRunner::new(m, SmpEngineKind::Interpreter)
        .with_slice_budget(7)
        .run(m.initial_cpu_state(), budget)
        .unwrap();
    assert_eq!(run.vcpus[0].retired, budget);
    run.vcpus[0].state.clone()
}

#[test]
fn sub_tick_slices_retain_every_retirement() {
    let m = spin(1);
    assert_eq!(retire(&m, 640).x[1], 9);
    assert_eq!(m.timer().now().unwrap(), 10);
}

#[test]
fn online_secondary_does_not_charge_shared_clock() {
    let m = spin(2);
    let cpu = m.initial_cpu_state();
    let mut regs = [0; 31];
    regs[..3].copy_from_slice(&[0xc400_0003, 1, cpu.pc]);
    m.psci().handle(0, &mut regs).unwrap();
    assert!(m.psci().take_secondary_start(1).unwrap().is_some());
    let run = Arm64SmpRunner::new(&m, SmpEngineKind::Interpreter)
        .with_slice_budget(256)
        .run_restored(&[cpu.clone(), cpu], 8192)
        .unwrap();
    assert!(run.vcpus[1].retired >= 64);
    assert_eq!(run.vcpus[0].retired, 8192);
    assert_eq!(m.timer().now().unwrap(), 128);
}

#[test]
fn timer_v1_restores_whole_ticks_and_discards_carry() {
    let m = spin(1);
    retire(&m, 127);
    let mut bytes = Vec::new();
    m.timer().save_to(&mut bytes).unwrap();
    assert_eq!(bytes.len(), 18 + 32);
    m.timer().load_from(1, &mut bytes.as_slice()).unwrap();
    assert_eq!(m.timer().now().unwrap(), 1);
    retire(&m, 63);
    assert_eq!(m.timer().now().unwrap(), 1);
    retire(&m, 1);
    assert_eq!(m.timer().now().unwrap(), 2);
}

fn parked_bsp(kind: SmpEngineKind) {
    let mut m = build_machine(TEST_RAM_MIB, 2);
    m.write_u32(GICD_CTLR, 2).unwrap();
    m.write_u32(GICR0_WAKER, 0).unwrap();
    m.write_u32(GICR0_ISENABLER0, 1 << 5).unwrap();
    for (id, value) in [(ICC_PMR_EL1, 0xff), (ICC_IGRPEN1_EL1, 1)] {
        assert!(m.gic().sysreg_write(0, id, value).unwrap());
    }
    // Keep IRQ masked in PSTATE and acknowledge SGI 5 after WFI. Even
    // exhausting all 64 spurious wakes cannot retire 8 ticks on the BSP.
    let mut bsp = Asm::new();
    bsp.mov_imm(6, 64);
    bsp.label("park");
    bsp.wfi();
    bsp.mrs(4, ICC_IAR1_EL1);
    bsp.cmp_imm(4, 5);
    bsp.bcond(0, "stop");
    bsp.sub_imm(6, 6, 1);
    bsp.cbnz(6, "park", true);
    bsp.label("stop");
    hvc_system_off(&mut bsp);
    write_words(m.memory(), ENTRY_PA, &bsp.finish());

    let mut ap = Asm::new();
    ap.mrs(1, CNTVCT);
    ap.add_imm(1, 1, 8);
    ap.label("poll");
    ap.mrs(2, CNTVCT);
    ap.cmp_reg(2, 1);
    ap.bcond(3, "poll");
    ap.mov_imm(3, 0x0500_0001);
    ap.msr(ICC_SGI1R_EL1, 3);
    ap.label("done");
    ap.b("done");
    write_words(m.memory(), VECTOR_PA, &ap.finish());
    let run = run_pair(&m, kind, 10_000_000, false);
    let [bsp, ap] = &run.vcpus[..] else {
        panic!("expected two CPUs")
    };
    assert_eq!(bsp.reason, ExitReason::SystemOff);
    assert_eq!(bsp.state.x[4], 5, "{kind:?} AP counter {}", ap.state.x[2]);
    assert!(ap.state.x[2] >= ap.state.x[1] && ap.state.x[1] >= 8);
}

#[test]
fn parked_bsp_interpreter() {
    parked_bsp(SmpEngineKind::Interpreter);
}

#[test]
fn parked_bsp_jit() {
    parked_bsp(SmpEngineKind::Jit);
}

#[test]
fn deadline_jump_discards_carry() {
    let m = spin(1);
    retire(&m, 63);
    m.timer().advance_to_tick(100).unwrap();
    retire(&m, 1);
    assert_eq!(m.timer().now().unwrap(), 100);
    retire(&m, 63);
    assert_eq!(m.timer().now().unwrap(), 101);
}

#[test]
fn realtime_round_trip_discards_carry() {
    let m = spin(1);
    retire(&m, 63);
    Arm64SmpRunner::new(&m, SmpEngineKind::Interpreter)
        .with_realtime(true)
        .run(m.initial_cpu_state(), 1)
        .unwrap();
    let now = m.timer().now().unwrap();
    retire(&m, 1);
    assert_eq!(m.timer().now().unwrap(), now);
    retire(&m, 63);
    assert_eq!(m.timer().now().unwrap(), now + 1);
}

fn online_pair(m: &Arm64Machine) -> [CpuState; 2] {
    let mut regs = [0; 31];
    regs[..3].copy_from_slice(&[0xc400_0003, 1, VECTOR_PA]);
    m.psci().handle(0, &mut regs).unwrap();
    assert!(m.psci().take_secondary_start(1).unwrap().is_some());
    let cpu = m.initial_cpu_state();
    let mut secondary = cpu.clone();
    secondary.pc = VECTOR_PA;
    [cpu, secondary]
}

fn run_pair(
    m: &Arm64Machine,
    kind: SmpEngineKind,
    budget: u64,
    realtime: bool,
) -> fyrun_machine_arm64::smp::SmpRunOutcome {
    let cpus = online_pair(m);
    let runner = Arm64SmpRunner::new(m, kind)
        .with_slice_budget(128)
        .with_realtime(realtime);
    std::thread::scope(|scope| {
        let task = scope.spawn(|| runner.run_restored(&cpus, budget));
        let start = Instant::now();
        while !task.is_finished() && start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(1));
        }
        if !task.is_finished() {
            m.wake().request_stop();
            panic!("SMP WFI timed out");
        }
        task.join().unwrap().unwrap()
    })
}

const DISTANT: u64 = 5_000_000;

fn bsp_with_deadline() -> Arm64Machine {
    let mut m = build_machine(TEST_RAM_MIB, 2);
    m.write_u32(GICD_CTLR, 2).unwrap();
    m.write_u32(GICR0_WAKER, 0).unwrap();
    m.write_u32(GICR0_ISENABLER0, 1 << 27).unwrap();
    for (id, value) in [(ICC_PMR_EL1, 0xff), (ICC_IGRPEN1_EL1, 1)] {
        assert!(m.gic().sysreg_write(0, id, value).unwrap());
    }
    let deadline = DISTANT;
    let mut bsp = Asm::new();
    bsp.mov_imm(1, deadline);
    bsp.msr(CNTV_CVAL_EL0, 1);
    bsp.mov_imm(1, 1);
    bsp.msr(CNTV_CTL_EL0, 1);
    bsp.wfi();
    bsp.mrs(4, ICC_IAR1_EL1);
    bsp.mrs(5, CNTVCT);
    hvc_system_off(&mut bsp);
    write_words(m.memory(), ENTRY_PA, &bsp.finish());

    m
}

fn distant_smp_deadline(kind: SmpEngineKind) {
    let m = bsp_with_deadline();
    let deadline = DISTANT;
    let mut ap = Asm::new();
    ap.mov_imm(1, 500_000);
    ap.label("active");
    ap.mrs(2, CNTVCT);
    ap.sub_imm(1, 1, 1);
    ap.cbnz(1, "active", true);
    ap.mrs(3, CNTVCT);
    ap.wfi();
    let code = ap.finish();
    let after_wfi = VECTOR_PA + code.len() as u64 * 4;
    write_words(m.memory(), VECTOR_PA, &code);
    let run = run_pair(&m, kind, 10_000_000, false);
    let bsp = &run.vcpus[0];
    let ap = &run.vcpus[1];
    assert_eq!(ap.state.x[1], 0, "timer woke BSP before AP finished");
    assert!((1..deadline).contains(&ap.state.x[3]));
    assert_eq!(ap.state.pc, after_wfi);
    assert_eq!(bsp.state.x[4..=5], [27, deadline]);
    assert_eq!(bsp.reason, ExitReason::SystemOff);
}

#[test]
fn smp_deadline_interpreter() {
    distant_smp_deadline(SmpEngineKind::Interpreter);
}

#[test]
fn smp_deadline_jit() {
    distant_smp_deadline(SmpEngineKind::Jit);
}

fn exhausted_ap(kind: SmpEngineKind, timed: bool, realtime: bool) {
    let m = if timed {
        bsp_with_deadline()
    } else {
        let m = build_machine(TEST_RAM_MIB, 2);
        let mut bsp = Asm::new();
        bsp.wfi();
        // A host wake must not let the guest run past its WFI.
        hvc_system_off(&mut bsp);
        write_words(m.memory(), ENTRY_PA, &bsp.finish());
        m
    };
    let mut ap = Asm::new();
    ap.label("spin");
    ap.b("spin");
    write_words(m.memory(), VECTOR_PA, &ap.finish());
    let run = run_pair(&m, kind, 8192, realtime);
    let bsp = &run.vcpus[0];
    let ap = &run.vcpus[1];
    assert_eq!(ap.reason, ExitReason::Budget);
    assert_eq!(ap.retired, 8192);
    assert!(m.psci().is_online(1).unwrap());
    if timed {
        assert_eq!(bsp.state.x[4], 27);
        if realtime {
            assert!(bsp.state.x[5] >= DISTANT);
        } else {
            assert_eq!(bsp.state.x[5], DISTANT);
        }
        assert_eq!(bsp.reason, ExitReason::SystemOff);
    } else {
        assert_eq!(bsp.reason, ExitReason::Budget);
        assert_eq!(bsp.state.pc, ENTRY_PA + 4);
    }
}

#[test]
fn exhausted_ap_allows_bsp_timer_jump() {
    for kind in [SmpEngineKind::Interpreter, SmpEngineKind::Jit] {
        exhausted_ap(kind, true, false);
    }
}

#[test]
fn exhausted_ap_ends_untimed_wait_with_budget() {
    for kind in [SmpEngineKind::Interpreter, SmpEngineKind::Jit] {
        exhausted_ap(kind, false, false);
    }
}

#[test]
fn exhausted_ap_ends_realtime_wait_with_budget() {
    for kind in [SmpEngineKind::Interpreter, SmpEngineKind::Jit] {
        exhausted_ap(kind, false, true);
    }
}

#[test]
fn exhausted_ap_preserves_realtime_deadline() {
    for kind in [SmpEngineKind::Interpreter, SmpEngineKind::Jit] {
        exhausted_ap(kind, true, true);
    }
}

#[test]
fn realtime_wfi_ignores_peer_rearms_mmio_and_self_sgis() {
    use fyrun_control::protocol::ControlHandler;
    use fyrun_machine_arm64::platform::Arm64ControlHandler;
    use std::sync::Arc;

    let mut m = build_machine(TEST_RAM_MIB, 2);
    m.write_u32(GICD_CTLR, 2).unwrap();
    for id in 0..2 {
        let frame = u64::from(id) * 0x2_0000;
        m.write_u32(GICR0_WAKER + frame, 0).unwrap();
        m.write_u32(GICR0_ISENABLER0 + frame, 1 << 5).unwrap();
        m.gic().sysreg_write(id, ICC_PMR_EL1, 0xf8).unwrap();
        m.gic().sysreg_write(id, ICC_IGRPEN1_EL1, 1).unwrap();
    }
    let cpus = online_pair(&m);
    let mut ap = Asm::new();
    ap.wfi();
    ap.mrs(4, ICC_IAR1_EL1);
    hvc_system_off(&mut ap);
    write_words(m.memory(), VECTOR_PA, &ap.finish());

    const ROUNDS: u64 = 512;
    let mut bsp = Asm::new();
    bsp.wfi();
    bsp.mrs(4, ICC_IAR1_EL1);
    bsp.msr(ICC_EOIR1_EL1, 4);
    bsp.mov_imm(1, ROUNDS);
    bsp.mov_imm(2, GICD_CTLR);
    bsp.mov_imm(3, 2);
    bsp.mov_imm(5, 0x0500_0001);
    bsp.mov_imm(6, 240_000_000);
    bsp.mov_imm(7, 1);
    bsp.label("rearm");
    bsp.msr(CNTV_TVAL_EL0, 6);
    bsp.msr(CNTV_CTL_EL0, 7);
    bsp.str32(3, 2, 0);
    bsp.msr(ICC_SGI1R_EL1, 5);
    bsp.mrs(4, ICC_IAR1_EL1);
    bsp.msr(ICC_EOIR1_EL1, 4);
    bsp.sub_imm(1, 1, 1);
    bsp.cbnz(1, "rearm", true);
    bsp.wfi();
    write_words(m.memory(), ENTRY_PA, &bsp.finish());

    let m = Arc::new(m);
    let control = Arm64ControlHandler::new(m.clone());
    let runner = Arm64SmpRunner::new(&m, SmpEngineKind::Interpreter).with_realtime(true);
    let run = std::thread::scope(|scope| {
        let task = scope.spawn(|| runner.run_restored(&cpus, 100_000));
        let wait = |done: &dyn Fn() -> bool| {
            let start = Instant::now();
            while !done() && !task.is_finished() {
                if start.elapsed() > Duration::from_secs(3) {
                    m.wake().request_stop();
                    panic!("timed out at {} exits", control.status().vm_exits);
                }
                std::thread::yield_now();
            }
        };
        // Both guests have exited on WFI. Only the BSP should exit again
        // during the loop, and each rising SGI should notify exactly once.
        wait(&|| control.status().vm_exits >= 2);
        let seq = m.wake().current_seq();
        m.gic().sysreg_write(0, ICC_SGI1R_EL1, 0x0500_0001).unwrap();
        wait(&|| control.status().vm_exits >= 3);
        let wakes = m.wake().current_seq() - seq;
        m.gic().sysreg_write(0, ICC_SGI1R_EL1, 0x0500_0002).unwrap();
        wait(&|| task.is_finished());
        let run = task.join().unwrap().unwrap();
        assert_eq!(wakes, ROUNDS + 1);
        run
    });
    assert_eq!(run.vcpus[0].state.x[1], 0);
    assert_eq!(run.vcpus[1].state.x[4], 5);
    assert_eq!(run.vcpus[1].reason, ExitReason::SystemOff);
    assert_eq!(control.status().vm_exits, 4);
}

#[test]
fn isr_tracks_group_changes_and_ram_only_lpi_enable() {
    use std::sync::atomic::Ordering;
    let mut m = build_machine(TEST_RAM_MIB, 1);
    m.write_u32(GICD_CTLR, 3).unwrap();
    m.write_u32(GICR0_WAKER, 0).unwrap();
    m.write_u32(GICR0_CTLR, 1).unwrap();
    m.write_u64(GICR0_PROPBASER, DATA_PA | 15).unwrap();
    for (id, value) in [
        (ICC_PMR_EL1, 0xf8),
        (ICC_IGRPEN0_EL1, 1),
        (ICC_IGRPEN1_EL1, 1),
    ] {
        m.gic().sysreg_write(0, id, value).unwrap();
    }
    m.write_u32(GICR_BASE + 0x1_0200, 8).unwrap();
    let seq = m.wake().current_seq();
    assert_eq!(m.gic().isr_el1(0).unwrap(), 0);
    m.write_u32(GICR0_ISENABLER0, 8).unwrap();
    assert_eq!(m.wake().current_seq(), seq + 1);
    assert_eq!(m.gic().isr_el1(0).unwrap(), 0x80);
    m.write_u32(GICR0_IGROUPR0, !8).unwrap();
    assert_eq!(m.gic().isr_el1(0).unwrap(), 0x40);
    m.write_u32(GICR_BASE + 0x1_0280, 8).unwrap();
    m.write_u32(ITS_CTLR, 1).unwrap();
    m.map_msi_event(0x30, 0, 8192, 0).unwrap();
    m.gic().deliver_msi(0x30, 0).unwrap();
    assert_eq!(m.gic().isr_el1(0).unwrap(), 0);
    assert_eq!(m.gic().irq_flag(0).unwrap().load(Ordering::Acquire), 0);
    m.write_u8(DATA_PA, 0xa1).unwrap();
    assert_eq!(m.gic().isr_el1(0).unwrap(), 0x80);
    m.write_u8(DATA_PA, 0).unwrap();
    assert_eq!(m.gic().isr_el1(0).unwrap(), 0);
    assert_eq!(m.gic().irq_flag(0).unwrap().load(Ordering::Acquire), 0);
}

#[test]
fn private_deadlines_skip_peers_masked_and_elapsed_timers() {
    use fyrun_machine_arm64::platform::timer::CNTP_CVAL_EL0;
    let m = build_machine(TEST_RAM_MIB, 2);
    let t = m.timer();
    t.write_sysreg(0, CNTV_CVAL_EL0, 10).unwrap();
    t.write_sysreg(0, CNTV_CTL_EL0, 1).unwrap();
    t.write_sysreg(1, CNTP_CVAL_EL0, 20).unwrap();
    t.write_sysreg(1, CNTP_CTL_EL0, 3).unwrap();
    assert_eq!(t.next_future_deadline_tick_for_vcpu(1).unwrap(), None);
    t.write_sysreg(1, CNTP_CTL_EL0, 1).unwrap();
    assert_eq!(t.next_future_deadline_tick_for_vcpu(1).unwrap(), Some(20));
    t.advance(10).unwrap();
    assert_eq!(t.next_future_deadline_tick_for_vcpu(0).unwrap(), None);
}
