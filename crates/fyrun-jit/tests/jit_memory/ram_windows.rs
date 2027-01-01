#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]

use crate::common::*;
use crate::common::{Bus, LeaseBus};
use fyrun_arm64::atomic::{AtomicOp, ExclusiveMonitor};
use fyrun_arm64::{
    CpuState, ExitReason, Interpreter, Platform, TranslationMode, default_macos_config,
};
use fyrun_jit::{JitPlatform, LeasedRam, Ram, SharedCodeCache, Tier1JitEngine};
use fyrun_machine_arm64::{Arm64SmpRunner, SmpEngineKind};
use fyrun_memory::{AlignedBacking, GuestMemoryManager};
use fyrun_types::{AddressRangeKind, BusAccessResult, Gpa, MemoryLayout, MemoryProt, VmmError};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const SEC_ENTRY_PA: u64 = RAM_BASE + 0x4000;

fn put_words_slice(buf: &mut [u8], offset: usize, words: &[u32]) {
    for (slot, w) in buf[offset..].as_chunks_mut::<4>().0.iter_mut().zip(words) {
        slot.copy_from_slice(&w.to_le_bytes());
    }
}

#[test]
fn r4_01_permissions_enforced_on_leased_ram_and_guest_memory() {
    let layout = MemoryLayout::macos_q35();
    let cases = [
        (
            "RX",
            MemoryProt {
                read: true,
                write: false,
                execute: true,
            },
        ),
        (
            "WO",
            MemoryProt {
                read: false,
                write: true,
                execute: false,
            },
        ),
        (
            "NONE",
            MemoryProt {
                read: false,
                write: false,
                execute: false,
            },
        ),
    ];
    for (name, prot) in cases {
        let mem = Arc::new(GuestMemoryManager::empty(layout).unwrap());
        let backing = Arc::new(AlignedBacking::allocate(0x1000).unwrap());
        mem.map_region_slice(
            Gpa(0),
            backing,
            0,
            0x1000,
            AddressRangeKind::Ram,
            prot,
            false,
        )
        .unwrap();
        let mut lease = LeasedRam::new(&mem, Gpa(0), 0x1000).unwrap();
        let mut mem_ref = mem.as_ref();
        let mut buf = [0u8; 4];

        if !prot.read {
            assert!(
                matches!(
                    lease.read_ram_scalar(Gpa(0), &mut buf),
                    Err(VmmError::MemoryMap(_))
                ),
                "{name} LeasedRam read"
            );
            assert!(
                matches!(
                    mem_ref.read_ram_scalar(Gpa(0), &mut buf),
                    Err(VmmError::MemoryMap(_))
                ),
                "{name} &GuestMemory read"
            );
        } else {
            assert!(lease.read_ram_scalar(Gpa(0), &mut buf).unwrap());
            assert!(mem_ref.read_ram_scalar(Gpa(0), &mut buf).unwrap());
        }
        if !prot.write {
            assert!(
                matches!(
                    lease.write_ram_scalar(Gpa(0), &buf),
                    Err(VmmError::MemoryMap(_))
                ),
                "{name} LeasedRam write"
            );
            assert!(
                matches!(
                    mem_ref.write_ram_scalar(Gpa(0), &buf),
                    Err(VmmError::MemoryMap(_))
                ),
                "{name} &GuestMemory write"
            );
        } else {
            assert!(lease.write_ram_scalar(Gpa(0), &buf).unwrap());
            assert!(mem_ref.write_ram_scalar(Gpa(0), &buf).unwrap());
        }
        // Atomic RMW ALWAYS requires BOTH read and write.
        assert!(
            matches!(
                lease.atomic_ram(Gpa(0), AtomicOp::Swp, 1, 0, 4),
                Err(VmmError::MemoryMap(_))
            ),
            "{name} LeasedRam atomic"
        );
        assert!(
            matches!(
                mem_ref.atomic_ram(Gpa(0), AtomicOp::Swp, 1, 0, 4),
                Err(VmmError::MemoryMap(_))
            ),
            "{name} &GuestMemory atomic"
        );
    }
}

#[test]
fn r4_02_unaligned_host_backing_rejected_without_tearing() {
    let layout = MemoryLayout::macos_q35();
    let mem = Arc::new(GuestMemoryManager::empty(layout).unwrap());
    let backing = Arc::new(AlignedBacking::allocate(0x2000).unwrap());
    // Intentionally offset by 1 byte so GPA 0 has host_ptr % 4 == 1.
    mem.map_region_slice(
        Gpa(0),
        backing,
        1,
        0x1000,
        AddressRangeKind::Ram,
        MemoryProt::RWX,
        false,
    )
    .unwrap();
    let mut lease = LeasedRam::new(&mem, Gpa(0), 0x1000).unwrap();
    let mut mem_ref = mem.as_ref();
    let mut buf = [0u8; 4];

    assert!(matches!(
        lease.read_ram_scalar(Gpa(0), &mut buf),
        Err(VmmError::MemoryMap(_))
    ));
    assert!(matches!(
        lease.write_ram_scalar(Gpa(0), &buf),
        Err(VmmError::MemoryMap(_))
    ));
    assert!(matches!(
        lease.atomic_ram(Gpa(0), AtomicOp::Swp, 1, 0, 4),
        Err(VmmError::MemoryMap(_))
    ));
    assert!(matches!(
        mem_ref.read_ram_scalar(Gpa(0), &mut buf),
        Err(VmmError::MemoryMap(_))
    ));
    assert!(matches!(
        mem_ref.write_ram_scalar(Gpa(0), &buf),
        Err(VmmError::MemoryMap(_))
    ));
    assert!(matches!(
        mem_ref.atomic_ram(Gpa(0), AtomicOp::Swp, 1, 0, 4),
        Err(VmmError::MemoryMap(_))
    ));

    // Interpreter instruction fetch must propagate the alignment error instead of tearing.
    let mut vm_lease =
        Interpreter::new(default_macos_config(), TranslationMode::SoftTlb, lease, 0).unwrap();
    assert!(matches!(vm_lease.step(), Err(VmmError::MemoryMap(_))));
    let mut vm_ref = Interpreter::new(
        default_macos_config(),
        TranslationMode::SoftTlb,
        mem.as_ref(),
        0,
    )
    .unwrap();
    assert!(matches!(vm_ref.step(), Err(VmmError::MemoryMap(_))));
}

#[test]
fn r4_04_moving_ram_window_preserves_dispatch_and_probe_boundaries() {
    struct MovingRam {
        a: LeaseBus,
        b: LeaseBus,
        ram_calls: Arc<AtomicU64>,
        switch_at: u64,
    }
    impl Platform for MovingRam {
        fn read(&mut self, gpa: Gpa, bytes: &mut [u8]) -> Result<BusAccessResult, VmmError> {
            self.a.read(gpa, bytes)
        }
        fn write(&mut self, gpa: Gpa, bytes: &[u8]) -> Result<BusAccessResult, VmmError> {
            self.a.write(gpa, bytes)
        }
        fn is_ram_pa(&self, gpa: Gpa, len: usize) -> bool {
            self.a.is_ram_pa(gpa, len)
        }
    }
    impl JitPlatform for MovingRam {
        fn ram(&self) -> Option<Ram<'_>> {
            let n = self.ram_calls.fetch_add(1, Ordering::AcqRel) + 1;
            if n >= self.switch_at {
                self.b.ram()
            } else {
                self.a.ram()
            }
        }
    }

    let mut bus_a = Bus::new(4096);
    let mut bus_b = Bus::new(4096);
    bus_b.start = 0x2000;
    put_words_slice(&mut bus_a.ram, 0, &[0xd280_0160, 0xd503_201f]); // mov x0, #11; nop
    put_words_slice(&mut bus_b.ram, 0, &[0xd280_02c0, 0xd503_201f]); // mov x0, #22; nop
    let a = LeaseBus::from_bus(&bus_a);
    let b = LeaseBus::from_bus(&bus_b);

    // Shared dispatch rejects a different window on the final ram() borrow.
    let mut jit = Tier1JitEngine::new_shared(
        default_macos_config(),
        MovingRam {
            a: a.clone(),
            b: b.clone(),
            ram_calls: Arc::new(AtomicU64::new(0)),
            switch_at: 2,
        },
        0,
        Arc::new(SharedCodeCache::new(65536).unwrap()),
    )
    .unwrap();
    let out = jit.run(1).unwrap();
    assert_eq!(out.retired, 1);
    assert_eq!(jit.state().x[0], 11, "stale window executed buffer b");
    assert_eq!(jit.stats().slow_steps, 1);

    // Private dispatch keeps the original window pinned through compilation and execution.
    let ram_calls = Arc::new(AtomicU64::new(0));
    let mut private = Tier1JitEngine::with_arena(
        default_macos_config(),
        MovingRam {
            a: a.clone(),
            b: b.clone(),
            ram_calls: ram_calls.clone(),
            switch_at: 2,
        },
        0,
        65536,
    )
    .unwrap();
    assert_eq!(private.run(1).unwrap().retired, 1);
    assert_eq!(private.state().x[0], 11);
    assert_eq!(private.stats().slow_steps, 0);
    assert_eq!(ram_calls.load(Ordering::Acquire), 1);
    assert_eq!(private.run(1).unwrap().retired, 1);
    assert_eq!(private.stats().slow_steps, 1);
    assert_eq!(ram_calls.load(Ordering::Acquire), 2);

    // The XMM probe retains its final window check.
    let mut jit2 = Tier1JitEngine::with_arena(
        default_macos_config(),
        MovingRam {
            a,
            b,
            ram_calls: Arc::new(AtomicU64::new(0)),
            switch_at: 2,
        },
        0,
        65536,
    )
    .unwrap();
    assert!(matches!(
        jit2.run_one_block_checking_xmm(1),
        Err(VmmError::InvalidConfig(_))
    ));
}

#[test]
fn r4_05_offline_secondary_timer_does_not_block_bsp_wfi() {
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
        let gicr1 = GICR_BASE + 0x2_0000;
        machine.write_u32(gicr1 + 0x14, 0).unwrap();
        machine.write_u32(gicr1 + 0x1_0080, 0xffff_ffff).unwrap();
        machine.write_u32(gicr1 + 0x1_0100, 0x0800_0000).unwrap();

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

        // Secondary enables its GICv3 CPU interface, arms CNTV_CVAL = 24M, marks done, then CPU_OFF.
        let sec_done = RESULT_PA + 8;
        let mut sec = Asm::new();
        sec.mov_imm32(1, 7);
        sec.msr(ICC_SRE_EL1, 1);
        sec.mov_imm32(1, 0xf8);
        sec.msr(ICC_PMR_EL1, 1);
        sec.mov_imm32(1, 1);
        sec.msr(ICC_IGRPEN1_EL1, 1);
        sec.mov_imm(1, 24_000_000);
        sec.msr(0xdf1a, 1);
        sec.mov_imm32(1, 1);
        sec.msr(CNTV_CTL_EL0, 1);
        sec.mov_imm(2, sec_done);
        sec.str64(1, 2, 0);
        sec.mov_imm(0, 0x8400_0002); // PSCI_CPU_OFF
        sec.hvc(0);
        sec.label("sh");
        sec.b("sh");

        let mut bsp = Asm::new();
        bsp.mov_imm(0, 0xC400_0003);
        bsp.mov_imm(1, 1);
        bsp.mov_imm(2, SEC_ENTRY_PA);
        bsp.mov_imm(3, 0);
        bsp.hvc(0);
        bsp.mov_imm(2, sec_done);
        bsp.label("wsec");
        bsp.ldr64(3, 2, 0);
        bsp.cbz(3, "wsec", true);
        bsp.label("wait_off");
        bsp.mov_imm(0, 0xC400_0004);
        bsp.mov_imm(1, 1);
        bsp.mov_imm(2, 0);
        bsp.hvc(0);
        bsp.cmp_imm(0, 1);
        bsp.bcond(COND_NE, "wait_off");
        bsp.mov_imm(1, VECTOR_PA);
        bsp.msr(0xc600, 1);
        bsp.mov_imm32(2, 7);
        bsp.msr(ICC_SRE_EL1, 2);
        bsp.mov_imm32(2, 0xf8);
        bsp.msr(ICC_PMR_EL1, 2);
        bsp.mov_imm32(2, 1);
        bsp.msr(ICC_IGRPEN1_EL1, 2);
        bsp.mov_imm(2, 48_000_000);
        bsp.msr(0xdf1a, 2);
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
        assert!(machine.timer().now().unwrap() >= 48_000_000);
    }
}

#[test]
fn r4_06_up_to_smp_flip_flushes_native_store_block() {
    struct FlipBus {
        bus: LeaseBus,
        smp: Arc<AtomicBool>,
        monitor: Arc<ExclusiveMonitor>,
        writes: Arc<AtomicU64>,
    }
    impl Platform for FlipBus {
        fn read(&mut self, gpa: Gpa, bytes: &mut [u8]) -> Result<BusAccessResult, VmmError> {
            self.bus.read(gpa, bytes)
        }
        fn write(&mut self, gpa: Gpa, bytes: &[u8]) -> Result<BusAccessResult, VmmError> {
            self.writes.fetch_add(1, Ordering::Relaxed);
            self.bus.write(gpa, bytes)
        }
        fn is_ram_pa(&self, gpa: Gpa, len: usize) -> bool {
            self.bus.is_ram_pa(gpa, len)
        }
        fn is_smp(&self) -> bool {
            self.smp.load(Ordering::Acquire)
        }
        fn exclusive_monitor(&self) -> Option<&Arc<ExclusiveMonitor>> {
            Some(&self.monitor)
        }
    }
    impl JitPlatform for FlipBus {
        fn ram(&self) -> Option<Ram<'_>> {
            self.bus.ram()
        }
    }

    let mut bus = Bus::new(8192);
    // `str x2, [x1]; b 0` — loops on a single store instruction.
    put_words_slice(&mut bus.ram, 0, &[0xf900_0022, 0x17ff_ffff]);
    let smp = Arc::new(AtomicBool::new(false));
    let writes = Arc::new(AtomicU64::new(0));
    let mut jit = Tier1JitEngine::with_arena(
        default_macos_config(),
        FlipBus {
            bus: LeaseBus::from_bus(&bus),
            smp: smp.clone(),
            monitor: ExclusiveMonitor::shared(2),
            writes: writes.clone(),
        },
        0,
        65536,
    )
    .unwrap();
    let mut s = CpuState::default();
    s.x[1] = 0x1000;
    s.x[2] = 0x55aa;
    jit.replace_state(s).unwrap();
    // Run in UP mode: warms native Fast-TLB store block.
    assert_eq!(jit.run(4).unwrap().retired, 4);
    let writes_after_up = writes.load(Ordering::Relaxed);
    let hits_after_up = jit.stats().fast_hits;
    // Flip to SMP dynamically: MUST NOT reuse UP native store block!
    smp.store(true, Ordering::Release);
    assert_eq!(jit.run(4).unwrap().retired, 4);
    assert_eq!(
        jit.stats().fast_hits,
        hits_after_up,
        "SMP reused UP native store"
    );
    assert!(
        writes.load(Ordering::Relaxed) >= writes_after_up + 2,
        "SMP store bypassed serialized slow path"
    );
}
