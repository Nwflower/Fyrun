//! Synthetic EL1 sequences for the Group 0 timer and interrupt interface.
use crate::common::*;
use fyrun_arm64::{CpuState, ExitReason, Platform};
use fyrun_machine_arm64::gic::sysreg::{
    ICC_AP0R0_EL1, ICC_BPR0_EL1, ICC_DIR_EL1, ICC_EOIR0_EL1, ICC_HPPIR0_EL1, ICC_IAR0_EL1,
    ICC_IGRPEN0_EL1, ICC_RPR_EL1, ICC_SGI0R_EL1,
};
use fyrun_machine_arm64::{Arm64Machine, Arm64SmpRunner, SmpEngineKind};
use fyrun_types::{GicV3InterruptSink, GicV3IrqKind, VmStateCodec};
use std::sync::atomic::Ordering;

const TIMER: u32 = 1 << 27;
const GROUP_SPI: u64 = GICD_BASE + 0x84;
const PEND: u64 = GICR_BASE + 0x1_0200;
const ACTIVE: u64 = GICR_BASE + 0x1_0300;

fn reg(m: &Arm64Machine, id: u16) -> u64 {
    m.gic().sysreg_read(0, id).unwrap().unwrap()
}

fn set(m: &Arm64Machine, id: u16, value: u64) {
    assert!(m.gic().sysreg_write(0, id, value).unwrap());
}

fn machine(count: u16) -> Arm64Machine {
    let mut m = build_machine(TEST_RAM_MIB, count);
    assert_eq!(m.read_u32(GROUP_SPI).unwrap(), u32::MAX);
    assert_eq!(m.read_u32(GICR0_IGROUPR0).unwrap(), u32::MAX);
    m.write_u32(GICD_CTLR, 3).unwrap();
    assert_eq!(m.read_u32(GICD_CTLR).unwrap(), 0x33);
    m.write_u32(GICR0_WAKER, 0).unwrap();
    m.write_u32(GICR0_IGROUPR0, !TIMER).unwrap();
    m.write_u32(GICR0_ISENABLER0, TIMER | (1 << 30)).unwrap();
    set(&m, ICC_PMR_EL1, 0xff);
    set(&m, ICC_IGRPEN0_EL1, 1);
    set(&m, ICC_IGRPEN1_EL1, 1);
    m
}

#[test]
fn independent_enables_masks_and_cross_group_preemption() {
    let mut m = machine(1);
    set(&m, ICC_BPR0_EL1, 4);
    assert_eq!(reg(&m, ICC_BPR0_EL1), 4);
    assert_eq!(reg(&m, ICC_BPR1_EL1), 3);
    set(&m, ICC_BPR0_EL1, 0);
    assert_eq!(reg(&m, ICC_BPR0_EL1), 2);
    m.write_u32(GICD_CTLR, 2).unwrap();
    m.write_u32(PEND, TIMER | (1 << 30)).unwrap();
    assert_eq!(reg(&m, ICC_IAR0_EL1), 1023);
    assert_eq!(m.gic().isr_el1(0).unwrap(), 0x80);
    set(&m, ICC_IGRPEN0_EL1, 0);
    m.write_u32(GICD_CTLR, 3).unwrap();
    assert_eq!(reg(&m, ICC_HPPIR0_EL1), 1023);
    set(&m, ICC_IGRPEN0_EL1, 1);
    set(&m, ICC_PMR_EL1, 0x80);
    assert_eq!(reg(&m, ICC_IAR0_EL1), 1023);
    assert_eq!(m.gic().isr_el1(0).unwrap(), 0);
    set(&m, ICC_PMR_EL1, 0xf8);
    assert_eq!(m.gic().isr_el1(0).unwrap(), 0xc0);
    assert_eq!(reg(&m, ICC_HPPIR0_EL1), 27);
    assert_eq!(reg(&m, ICC_IAR1_EL1), 30);
    assert_eq!(reg(&m, ICC_IAR0_EL1), 1023);
    m.write_u8(GICR_BASE + 0x1_0400 + 27, 0x40).unwrap();
    assert_eq!(m.gic().pending_irq(0).unwrap(), None);
    assert_ne!(m.gic().irq_flag(0).unwrap().load(Ordering::Acquire), 0);
    assert_eq!(reg(&m, ICC_IAR0_EL1), 27);
    assert_eq!(reg(&m, ICC_RPR_EL1), 0x40);
    assert_eq!(reg(&m, ICC_IAR0_EL1), 1023);
    // Reclassify the preempted G1 interrupt while G0 is running.
    m.write_u32(GICR0_IGROUPR0, !(TIMER | (1 << 30))).unwrap();
    let nested = save(&m);
    m.write_u32(GICR0_IGROUPR0, !TIMER).unwrap();
    m.gic().load_from(3, &mut nested.as_slice()).unwrap();
    set(&m, ICC_EOIR0_EL1, 30);
    assert_eq!(m.read_u32(ACTIVE).unwrap(), TIMER | (1 << 30));
    set(&m, ICC_EOIR1_EL1, 27);
    assert_eq!(reg(&m, ICC_RPR_EL1), 0x40);
    set(&m, ICC_EOIR0_EL1, 27);
    assert_eq!(reg(&m, ICC_RPR_EL1), 0x80);
    assert_eq!(m.read_u32(ACTIVE).unwrap(), 1 << 30);
    set(&m, ICC_EOIR1_EL1, 30);
    assert_eq!(reg(&m, ICC_RPR_EL1), 0xff);
}

#[test]
fn level_spi_reasserts_only_after_deactivation() {
    let mut m = machine(1);
    m.write_u32(GROUP_SPI, !2).unwrap();
    m.write_u32(GICD_ISENABLER1, 2).unwrap();
    m.gic().set_irq(GicV3IrqKind::Spi, 33, None, true).unwrap();
    assert_eq!(m.gic().pending_irq(0).unwrap(), None);
    assert_eq!(m.gic().pending_fiq(0).unwrap(), Some(33));
    assert_eq!(reg(&m, ICC_IAR0_EL1), 33);
    m.write_u32(GROUP_SPI, u32::MAX).unwrap();
    set(&m, ICC_EOIR1_EL1, 33);
    assert_eq!(reg(&m, ICC_RPR_EL1), 0x80);
    set(&m, ICC_EOIR0_EL1, 33);
    assert_eq!(m.gic().pending_irq(0).unwrap(), Some(33));
    m.write_u32(GROUP_SPI, !2).unwrap();
    assert_eq!(reg(&m, ICC_IAR0_EL1), 33);
    set(&m, ICC_CTLR_EL1, 2);
    set(&m, ICC_EOIR0_EL1, 33);
    assert_eq!(reg(&m, ICC_AP0R0_EL1), 0);
    assert_eq!(reg(&m, ICC_IAR0_EL1), 1023);
    assert_eq!(m.read_u32(GICD_BASE + 0x304).unwrap(), 2);
    set(&m, ICC_DIR_EL1, 33);
    assert_eq!(reg(&m, ICC_IAR0_EL1), 33);
}

#[test]
fn sgi0r_targets_group_zero_and_wakes_the_runner() {
    let mut m = machine(2);
    let second = 0x2_0000;
    m.write_u32(GICR0_WAKER + second, 0).unwrap();
    m.write_u32(GICR0_IGROUPR0 + second, !8).unwrap();
    m.write_u32(GICR0_ISENABLER0 + second, 8).unwrap();
    let gic = m.gic();
    gic.sysreg_write(1, ICC_PMR_EL1, 0xf8).unwrap();
    gic.sysreg_write(1, ICC_IGRPEN0_EL1, 1).unwrap();
    let _runner = Arm64SmpRunner::new(&m, SmpEngineKind::Interpreter);
    let seq = m.wake().current_seq();
    set(&m, ICC_SGI1R_EL1, (3 << 24) | 2);
    assert_eq!(gic.pending_fiq(1).unwrap(), None);
    set(&m, 0xc65f, (3 << 24) | 2);
    assert_eq!(ICC_SGI0R_EL1, 0xc65f);
    assert_ne!(seq, m.wake().current_seq());
    assert_eq!(gic.pending_fiq(0).unwrap(), None);
    assert_eq!(gic.pending_fiq(1).unwrap(), Some(3));
    assert_eq!(gic.sysreg_read(1, ICC_IAR0_EL1).unwrap(), Some(3));
}

fn execute(m: Arm64Machine, cpu: CpuState, steps: u64, kind: SmpEngineKind) -> CpuState {
    match kind {
        SmpEngineKind::Whp => unreachable!("software engine differential"),
        SmpEngineKind::Interpreter => run_interpreter(m, cpu, steps).0.state().clone(),
        #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
        SmpEngineKind::Jit => run_jit(m, cpu, steps).0.state().clone(),
    }
}

const ENGINES: &[SmpEngineKind] = &[
    SmpEngineKind::Interpreter,
    #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
    SmpEngineKind::Jit,
];

#[test]
fn fiq_vectors_masking_and_saved_state() {
    for &kind in ENGINES {
        for (el, sp, offset) in [(1, false, 0x100), (1, true, 0x300), (0, false, 0x500)] {
            let mut m = machine(1);
            m.write_u32(PEND, TIMER).unwrap();
            let mut cpu = m.initial_cpu_state();
            cpu.sys.vbar_el1 = VECTOR_PA;
            cpu.pstate.el = el;
            cpu.pstate.spsel = sp;
            cpu.pstate.daif = 14;
            cpu.pstate.nzcv = 9;
            cpu.pan = false;
            cpu.sys.sctlr_el1 &= !(1 << 23);
            let pc = cpu.pc;
            let state = execute(m, cpu, 1, kind);
            assert_eq!(state.pc, VECTOR_PA + offset);
            assert_eq!(state.sys.elr_el1, pc);
            let mode = (u64::from(el) << 2) | u64::from(sp);
            assert_eq!(state.sys.spsr_el1, 0x9000_0380 | mode);
            assert_eq!(state.pstate.el, 1);
            assert_eq!(state.pstate.daif, 15);
            assert!(state.pstate.spsel && state.pan);
        }
        let mut m = machine(1);
        m.write_u32(PEND, TIMER | (1 << 30)).unwrap();
        let mut cpu = m.initial_cpu_state();
        cpu.sys.vbar_el1 = VECTOR_PA;
        let mut asm = Asm::new();
        asm.mrs(3, 0xc608);
        asm.daif_clr(3);
        write_words(m.memory(), cpu.pc, &asm.finish());
        let state = execute(m, cpu, 3, kind);
        assert_eq!(state.x[3], 0xc0);
        assert_eq!(state.pc, VECTOR_PA + 0x300);
    }
}

#[test]
fn isr_is_privileged_and_read_only() {
    for &kind in ENGINES {
        for user in [false, true] {
            let m = machine(1);
            let mut cpu = m.initial_cpu_state();
            cpu.sys.vbar_el1 = VECTOR_PA;
            let mut asm = Asm::new();
            if user {
                cpu.pstate.el = 0;
                cpu.pstate.spsel = false;
                asm.mrs(0, 0xc608);
            } else {
                asm.msr(0xc608, 0);
            }
            write_words(m.memory(), cpu.pc, &asm.finish());
            let state = execute(m, cpu, 1, kind);
            assert_eq!(state.pc, VECTOR_PA + if user { 0x400 } else { 0x200 });
            assert_eq!(state.sys.esr_el1 >> 26, if user { 0x18 } else { 0 });
        }
    }
}

#[test]
fn smp_wfi_wakes_for_group_zero_timer_and_completes_guest_eoi() {
    for &kind in ENGINES {
        for realtime in [false, true] {
            timer_wfi(kind, realtime);
        }
    }
}

fn timer_wfi(kind: SmpEngineKind, realtime: bool) {
    use std::time::{Duration, Instant};
    let m = machine(2);
    let mut cpu = m.initial_cpu_state();
    cpu.sys.vbar_el1 = VECTOR_PA;
    cpu.pstate.daif = 14;
    let mut main = Asm::new();
    main.mov_imm(1, 240_000);
    main.msr(CNTV_TVAL_EL0, 1);
    main.mov_imm(1, 1);
    main.msr(CNTV_CTL_EL0, 1);
    main.wfi();
    main.emit(0);
    write_words(m.memory(), cpu.pc, &main.finish());
    let mut handler = Asm::new();
    handler.mrs(4, 0xc608);
    handler.mrs(5, 0xc640);
    handler.msr(CNTV_CTL_EL0, 31);
    handler.msr(0xc641, 5);
    hvc_system_off(&mut handler);
    write_words(m.memory(), VECTOR_PA + 0x300, &handler.finish());
    let runner = Arm64SmpRunner::new(&m, kind).with_realtime(realtime);
    let run = std::thread::scope(|scope| {
        let worker = scope.spawn(|| runner.run(cpu, 100));
        let start = Instant::now();
        while !worker.is_finished() && start.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(1));
        }
        m.wake().request_stop();
        worker.join().unwrap().unwrap()
    });
    assert_eq!(run.vcpus[0].reason, ExitReason::SystemOff);
    assert_eq!(run.vcpus[0].state.x[4..=5], [0x40, 27]);
    assert_eq!(reg(&m, ICC_AP0R0_EL1), 0);
    assert_eq!(m.gic().isr_el1(0).unwrap(), 0);
}

fn save(m: &Arm64Machine) -> Vec<u8> {
    let mut bytes = Vec::new();
    m.gic().save_to(&mut bytes).unwrap();
    bytes
}

#[test]
fn v3_restores_active_priorities_and_rejects_corruption_transactionally() {
    let mut m = machine(1);
    set(&m, ICC_BPR0_EL1, 4);
    m.write_u32(PEND, TIMER).unwrap();
    assert_eq!(reg(&m, ICC_IAR0_EL1), 27);
    m.write_u32(PEND, TIMER).unwrap();
    let bytes = save(&m);
    assert_eq!(m.gic().state_version(), 3);
    assert_eq!(&bytes[..4], &3u32.to_le_bytes());
    let restored = build_machine(TEST_RAM_MIB, 1);
    let gic = restored.gic();
    gic.load_from(3, &mut bytes.as_slice()).unwrap();
    assert_eq!(save(&restored), bytes);
    assert_eq!(reg(&restored, ICC_IGRPEN0_EL1), 1);
    assert_eq!(reg(&restored, ICC_BPR0_EL1), 4);
    assert_eq!(reg(&restored, ICC_AP0R0_EL1), 1 << 16);
    assert_eq!(reg(&restored, ICC_IAR0_EL1), 1023);
    set(&restored, ICC_EOIR0_EL1, 27);
    assert_eq!(gic.pending_fiq(0).unwrap(), Some(27));
    let before = save(&restored);
    let tag = bytes.windows(4).position(|w| w == b"AGRP").unwrap();
    let ext = tag - 6;
    let private_g0 = tag + 4 + 16 * 8;
    let mut old = bytes.clone();
    old.drain(tag..private_g0 + 4); // Earlier v3 without latched groups
    gic.load_from(3, &mut old.as_slice()).unwrap();
    assert_eq!(save(&restored), bytes);
    set(&restored, ICC_EOIR0_EL1, 27);
    let waker = ext - 15 - 2 - 84 + 4; // CPU interface, count, redistributor + WAKER
    for (index, value) in [
        (0, 4),
        (ext, 2),
        (ext + 1, 8),
        (waker, 2),
        (waker, 4),
        (private_g0, 1),
        (tag + 4, 1),
    ] {
        let mut bad = bytes.clone();
        bad[index] = value;
        assert!(gic.load_from(3, &mut bad.as_slice()).is_err());
    }
    for len in [0, ext, ext + 5, bytes.len() - 1] {
        assert!(gic.load_from(3, &mut &bytes[..len]).is_err());
    }
    let mut extra = bytes.clone();
    extra.push(0);
    assert!(gic.load_from(3, &mut extra.as_slice()).is_err());
    assert!(gic.load_from(2, &mut bytes.as_slice()).is_err());
    assert_eq!(save(&restored), before);
}

#[test]
fn legacy_v2_preserves_group_bits_and_defaults_only_new_registers() {
    let mut m = machine(1);
    m.write_u32(PEND, TIMER | (1 << 30)).unwrap();
    let mut legacy = save(&m);
    let ext = legacy.len() - 104 - 6;
    legacy.drain(ext..ext + 6);
    legacy[..4].copy_from_slice(&2u32.to_le_bytes());
    m.gic().load_from(2, &mut legacy.as_slice()).unwrap();
    assert_eq!(reg(&m, ICC_IGRPEN0_EL1), 0);
    assert_eq!(reg(&m, ICC_BPR0_EL1), 2);
    assert_eq!(reg(&m, ICC_AP0R0_EL1), 0);
    assert_eq!(m.pending_irq(0).unwrap(), Some(30));
    assert_eq!(m.pending_fiq(0).unwrap(), None);
    set(&m, ICC_IGRPEN0_EL1, 1);
    assert_eq!(m.pending_fiq(0).unwrap(), Some(27));
}

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
#[test]
fn asynchronous_fiq_interrupts_native_chain_with_irq_masked() {
    use std::sync::atomic::AtomicBool;
    use std::thread;
    use std::time::Duration;

    let m = machine(1);
    let mut cpu = m.initial_cpu_state();
    cpu.pstate.daif = 14;
    cpu.sys.vbar_el1 = VECTOR_PA;
    let mut main = Asm::new();
    main.mov_imm(1, RESULT_PA);
    main.label("spin");
    main.add_imm(3, 3, 1);
    main.str64(3, 1, 0);
    main.b("spin");
    write_words(m.memory(), cpu.pc, &main.finish());
    let mut handler = Asm::new();
    handler.mrs(4, 0xc640);
    hvc_system_off(&mut handler);
    write_words(m.memory(), VECTOR_PA + 0x300, &handler.finish());

    let memory = m.memory().clone();
    let gic = m.gic().clone();
    let done = AtomicBool::new(false);
    let budget = 20_000_000;
    let (jit, out) = thread::scope(|scope| {
        scope.spawn(|| {
            for _ in 0..20_000 {
                if done.load(Ordering::Acquire) {
                    break;
                }
                if read_u64(&memory, RESULT_PA) >= 1000 {
                    gic.set_irq(GicV3IrqKind::Ppi, 27, Some(0), true).unwrap();
                    break;
                }
                thread::sleep(Duration::from_micros(50));
            }
        });
        let result = run_jit(m, cpu, budget);
        done.store(true, Ordering::Release);
        result
    });
    assert_eq!(out.reason, ExitReason::SystemOff);
    assert_eq!(jit.state().x[4], 27);
    assert!(jit.stats().chained_transitions > 0);
    assert!(out.retired < budget / 2);
}

#[test]
fn bpr0_prevents_subpriority_preemption_and_prefers_highest_priority() {
    let mut m = machine(1);
    m.write_u32(GICR0_IGROUPR0, !(TIMER | 3)).unwrap();
    m.write_u32(GICR0_ISENABLER0, 3).unwrap();
    m.write_u32(GICR_BASE + 0x1_0400, 0x4048).unwrap();
    set(&m, ICC_BPR0_EL1, 3);
    m.write_u32(PEND, TIMER | 1).unwrap();
    assert_eq!(reg(&m, ICC_IAR0_EL1), 0);
    assert_eq!(reg(&m, ICC_RPR_EL1), 0x40);
    m.write_u32(PEND, 2).unwrap();
    assert_eq!(reg(&m, ICC_IAR0_EL1), 1023);
    set(&m, ICC_EOIR0_EL1, 0);
    assert_eq!(reg(&m, ICC_IAR0_EL1), 1);
    set(&m, ICC_EOIR0_EL1, 1);
    assert_eq!(reg(&m, ICC_IAR0_EL1), 27);
}

#[test]
fn machine_vmstate_recovers_pending_fiq_and_separate_per_cpu_state() {
    let mut m = machine(2);
    m.write_u32(PEND, TIMER).unwrap();
    m.gic().sysreg_write(1, ICC_BPR0_EL1, 6).unwrap();
    let cpus = vec![m.initial_cpu_state(); 2];
    let bytes = m.save_smp_vmstate(&cpus).unwrap();
    assert_eq!(reg(&m, ICC_IAR0_EL1), 27);
    set(&m, ICC_IGRPEN0_EL1, 0);
    m.gic().sysreg_write(1, ICC_BPR0_EL1, 2).unwrap();
    assert_eq!(m.restore_smp_vmstate(&bytes).unwrap(), cpus);
    assert_eq!(m.gic().pending_fiq(0).unwrap(), Some(27));
    assert_eq!(m.gic().sysreg_read(1, ICC_BPR0_EL1).unwrap(), Some(6));
    assert_eq!(m.gic().sysreg_read(1, ICC_IGRPEN0_EL1).unwrap(), Some(0));
    assert_eq!(m.save_smp_vmstate(&cpus).unwrap(), bytes);
}

#[test]
fn failed_lpi_restore_leaves_gic_and_pending_table_unchanged() {
    const GICR0_PENDBASER: u64 = GICR_BASE + 0x78;
    let mut src = machine(2);
    for cpu in 0..2 {
        src.gic()
            .set_irq(GicV3IrqKind::Lpi, 8192 + cpu, Some(cpu), true)
            .unwrap();
    }
    src.write_u64(GICR0_PENDBASER, DATA_PA).unwrap();
    src.write_u64(GICR0_PENDBASER + 0x2_0000, 0x8000_0000_0000)
        .unwrap();
    let dst = build_machine(TEST_RAM_MIB, 2);
    let before = save(&dst);
    let byte = || read_bytes(dst.memory(), DATA_PA + 0x400, 1);
    assert_eq!(byte(), [0]);
    assert!(dst.gic().load_from(3, &mut save(&src).as_slice()).is_err());
    assert_eq!(save(&dst), before);
    assert_eq!(byte(), [0]);
    src.write_u64(GICR0_PENDBASER + 0x2_0000, DATA_PA).unwrap();
    dst.gic().load_from(3, &mut save(&src).as_slice()).unwrap();
    assert_eq!(byte(), [3]); // Both LPIs share the destination byte.
}

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
#[test]
fn fiq_arriving_between_dispatch_check_and_native_entry_is_not_lost() {
    use fyrun_jit::{JitPlatform, Ram, Tier1JitEngine};
    use fyrun_types::{BusAccessResult, Gpa, VmmError};
    use std::sync::{Arc, atomic::AtomicU32};

    struct Late(Arm64Machine);
    impl Platform for Late {
        fn read(&mut self, gpa: Gpa, data: &mut [u8]) -> Result<BusAccessResult, VmmError> {
            self.0.read(gpa, data)
        }
        fn write(&mut self, gpa: Gpa, data: &[u8]) -> Result<BusAccessResult, VmmError> {
            self.0.write(gpa, data)
        }
        fn pending_fiq(&mut self, id: u16) -> Result<Option<u32>, VmmError> {
            let seen = self.0.gic().pending_fiq(id)?;
            if seen.is_none() {
                self.0.write_u32(PEND, TIMER)?;
            }
            Ok(seen)
        }
        fn irq_flag(&self, id: u16) -> Option<Arc<AtomicU32>> {
            self.0.irq_flag(id)
        }
    }
    impl JitPlatform for Late {
        fn ram(&self) -> Option<Ram<'_>> {
            self.0.ram()
        }
    }
    let m = machine(1);
    let mut cpu = m.initial_cpu_state();
    cpu.pstate.daif = 14;
    cpu.sys.vbar_el1 = VECTOR_PA;
    write_words(m.memory(), cpu.pc, &[0x9100_0463, 0x17ff_ffff]);
    write_words(m.memory(), VECTOR_PA + 0x300, &[0xd400_0022]); // HVC #1
    let mut jit = Tier1JitEngine::new(m.config().exec_config, Late(m), 0).unwrap();
    jit.replace_state(cpu).unwrap();
    let result = jit.run(100_000).unwrap();
    assert_eq!(result.reason, ExitReason::Hvc(1));
    assert_eq!(jit.state().x[3], 0);
    assert_eq!(reg(&jit.platform().0, ICC_IAR0_EL1), 27);
}

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
#[test]
fn masked_pending_level_does_not_disable_native_execution() {
    for (daif, pending) in [(14, 1 << 30), (13, TIMER)] {
        let mut m = machine(1);
        let mut cpu = m.initial_cpu_state();
        cpu.pstate.daif = daif;
        write_words(m.memory(), cpu.pc, &[0x9100_0463, 0x17ff_ffff]);
        m.write_u32(PEND, pending).unwrap();
        let (jit, out) = run_jit(m, cpu, 1000);
        assert_eq!(out.retired, 1000);
        assert_eq!(jit.stats().native_retired, 1000);
        assert_eq!(jit.stats().slow_steps, 0);
    }
}
