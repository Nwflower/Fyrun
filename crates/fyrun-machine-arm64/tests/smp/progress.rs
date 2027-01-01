#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]

use crate::common::*;
use crate::common::{Bus, LeaseBus};
use fyrun_arm64::{CpuState, ExitReason, Platform, default_macos_config};
use fyrun_jit::{DispatchBailReason, JitPlatform, Ram, Tier1JitEngine};
use fyrun_machine_arm64::smp::TlbiBroadcast;
use fyrun_machine_arm64::{Arm64SmpRunner, SmpEngineKind};
use fyrun_types::{BusAccessResult, Gpa, VmmError};
use std::cell::Cell;
use std::sync::Arc;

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
fn r3_04_sustained_late_broadcasts_make_bounded_progress() {
    struct StormBus {
        bus: LeaseBus,
        hub: Arc<TlbiBroadcast>,
        remaining: Cell<u64>,
        pure: bool,
    }
    impl Platform for StormBus {
        fn read(&mut self, gpa: Gpa, bytes: &mut [u8]) -> Result<BusAccessResult, VmmError> {
            self.bus.read(gpa, bytes)
        }
        fn write(&mut self, gpa: Gpa, bytes: &[u8]) -> Result<BusAccessResult, VmmError> {
            self.bus.write(gpa, bytes)
        }
        fn is_ram_pa(&self, gpa: Gpa, len: usize) -> bool {
            self.bus.is_ram_pa(gpa, len)
        }
        fn tlbi_sync(&self) -> Option<&Arc<TlbiBroadcast>> {
            Some(&self.hub)
        }
    }
    impl JitPlatform for StormBus {
        fn ram(&self) -> Option<Ram<'_>> {
            // Inject the late broadcast during the RAM borrow preceding native entry.
            if let Some(next) = self.remaining.get().checked_sub(1) {
                self.remaining.set(next);
                if self.pure {
                    self.hub.bump_epoch();
                } else {
                    self.hub.broadcast_tlbi(fyrun_arm64::Invalidate::All, 0);
                }
            }
            self.bus.ram()
        }
    }

    let mut bus = Bus::new(4096);
    put_words(&mut bus, 0, &[0x9100_0400, 0xd503_201f]); // add x0, x0, #1; nop
    for (pure, bumps, slow) in [(true, 4, 0), (true, 128, 1), (false, 128, 1)] {
        let plat = StormBus {
            bus: LeaseBus::from_bus(&bus),
            hub: TlbiBroadcast::shared(),
            remaining: Cell::new(bumps),
            pure,
        };
        let mut jit = Tier1JitEngine::with_arena(default_macos_config(), plat, 0, 65536).unwrap();
        jit.set_exit_profiling(true);
        let out = jit.run(1).unwrap();
        assert_eq!((out.steps, out.retired), (1, 1));
        assert_eq!(jit.state().x[0], 1);
        assert_eq!(bumps - jit.platform().remaining.get(), bumps.min(5));
        assert!((1..=2).contains(&jit.stats().compiled_blocks));
        assert_eq!(jit.stats().native_retired, 1 - slow);
        assert_eq!(jit.stats().slow_steps, slow);
        assert_eq!(
            jit.exit_profile().dispatch_bail_counts[DispatchBailReason::TlbiEpochChanged as usize],
            slow
        );
    }
}

#[test]
fn r3_05_and_r3_06_xmm_probe_protects_code_page_and_rejects_slow_only() {
    for word in [0x0000_0000u32, 0xd400_0002u32] {
        let mut bus = Bus::new(8192);
        put_words(&mut bus, 0, &[word]);
        let mut jit =
            Tier1JitEngine::with_arena(default_macos_config(), LeaseBus::from_bus(&bus), 0, 65536)
                .unwrap();
        assert!(
            jit.run_one_block_checking_xmm(4).is_err(),
            "slow-only word {word:#x} should fail XMM probe"
        );
    }

    let mut bus = Bus::new(16384);
    let page2 = 0x2000usize;
    put_words(&mut bus, 0, &[0xb900_0022, 0x1400_07ff]); // str w2, [x1]; b page2
    put_words(
        &mut bus,
        page2,
        &[
            0xd280_0020, // mov x0, #1
            0xd281_8c02, // movz x2, #0x0c60
            0xf2ba_5002, // movk x2, #0xd280, lsl #16 (`mov x0, #99`)
            0xb400_0064, // cbz x4, +12
            0xd100_0484, // sub x4, x4, #1
            0x17ff_f7fb, // b 0x0000
            0xd503_201f, // nop
        ],
    );
    let mut jit =
        Tier1JitEngine::with_arena(default_macos_config(), LeaseBus::from_bus(&bus), 0, 65536)
            .unwrap();
    let mut st = CpuState::default();
    st.x[1] = page2 as u64;
    st.x[2] = u64::from(0xd280_0020u32);
    st.x[4] = 1;
    jit.replace_state(st).unwrap();
    assert_eq!(jit.run(2).unwrap().retired, 2);
    assert_eq!(jit.state().pc, page2 as u64);
    let (r, ok) = jit.run_one_block_checking_xmm(1).unwrap();
    assert_eq!((r, ok), (1, true));
    assert_eq!(jit.state().x[0], 1);
    let out = jit.run(8).unwrap();
    assert_eq!(out.retired, 8);
    assert_eq!(
        jit.state().x[0],
        99,
        "XMM probe left stale writable Fast-TLB entry pointing at published code page"
    );
}

#[test]
fn r3_07_masked_rtc_does_not_wake_before_timer_deadline() {
    for kind in [SmpEngineKind::Interpreter, SmpEngineKind::Jit] {
        let mut machine = build_machine(TEST_RAM_MIB, 2);
        machine.write_u32(GICD_BASE, 0x32).unwrap();
        machine.write_u32(GICR0_WAKER, 0).unwrap();
        machine
            .write_u32(GICR_BASE + 0x1_0080, 0xffff_ffff)
            .unwrap();
        machine
            .write_u32(GICR_BASE + 0x1_0100, 0x0800_0000)
            .unwrap();
        machine.write_u32(RTC_BASE + 0x04, 1).unwrap(); // RTCMR = 1 (24M ticks)
        machine.write_u32(RTC_BASE + 0x10, 0).unwrap(); // RTCIMSC = 0 (masked)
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
        let mut bsp = Asm::new();
        bsp.mov_imm(1, VECTOR_PA);
        bsp.msr(0xc600, 1);
        bsp.mov_imm32(2, 7);
        bsp.msr(ICC_SRE_EL1, 2);
        bsp.mov_imm32(2, 0xf8);
        bsp.msr(ICC_PMR_EL1, 2);
        bsp.mov_imm32(2, 1);
        bsp.msr(ICC_IGRPEN1_EL1, 2);
        bsp.mov_imm(2, 48_000_000);
        bsp.msr(0xdf1a, 2); // CNTV_CVAL_EL0 = 48M
        bsp.mov_imm32(2, 1);
        bsp.msr(CNTV_CTL_EL0, 2);
        bsp.daif_clr(2);
        bsp.wfi();
        hvc_system_off(&mut bsp);
        write_words(machine.memory(), ENTRY_PA, &bsp.finish());

        let out = Arm64SmpRunner::new(&machine, kind)
            .run(machine.initial_cpu_state(), 200_000)
            .unwrap();
        assert_eq!(out.vcpus[0].reason, ExitReason::SystemOff);
        assert_eq!(read_u64(machine.memory(), RESULT_PA), 27);
        assert!(machine.timer().now().unwrap() >= 48_000_000);
    }

    let machine = build_machine(TEST_RAM_MIB, 2);
    let mut regs = [0u64; 31];
    regs[0] = 0xC400_0003;
    regs[1] = 1;
    regs[2] = SEC_ENTRY_PA;
    machine.psci().handle(0, &mut regs).unwrap();
    assert!(
        Arm64SmpRunner::new(&machine, SmpEngineKind::Interpreter)
            .run(machine.initial_cpu_state(), 16)
            .is_err()
    );
}
