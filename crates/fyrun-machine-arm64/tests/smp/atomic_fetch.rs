#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]

mod lse_barrier;

use crate::common::Bus;
use crate::common::*;
use fyrun_arm64::atomic::ExclusiveMonitor;
use fyrun_arm64::coherence::TlbiBroadcast;
use fyrun_arm64::{
    CpuState, ExitReason, Interpreter, Platform, TranslationMode, default_macos_config,
};
use fyrun_jit::LeasedRam;
use fyrun_machine_arm64::{Arm64SmpRunner, SmpEngineKind};
use fyrun_memory::GuestMemoryManager;
use fyrun_types::{BusAccessResult, Gpa, GuestMemory, MemoryLayout, VmmError};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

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

struct SharedLease {
    lease: LeasedRam,
    monitor: Arc<ExclusiveMonitor>,
}
impl Platform for SharedLease {
    fn read(&mut self, gpa: Gpa, bytes: &mut [u8]) -> Result<BusAccessResult, VmmError> {
        self.lease.read(gpa, bytes)
    }
    fn write(&mut self, gpa: Gpa, bytes: &[u8]) -> Result<BusAccessResult, VmmError> {
        self.lease.write(gpa, bytes)
    }
    fn is_ram_pa(&self, pa: Gpa, len: usize) -> bool {
        self.lease.is_ram_pa(pa, len)
    }
    fn is_smp(&self) -> bool {
        true
    }
    fn read_ram_scalar(&mut self, pa: Gpa, bytes: &mut [u8]) -> Result<bool, VmmError> {
        self.lease.read_ram_scalar(pa, bytes)
    }
    fn write_ram_scalar(&mut self, pa: Gpa, bytes: &[u8]) -> Result<bool, VmmError> {
        self.lease.write_ram_scalar(pa, bytes)
    }
    fn atomic_ram(
        &mut self,
        pa: Gpa,
        op: fyrun_arm64::atomic::AtomicOp,
        operand: u64,
        compare: u64,
        bytes: u8,
    ) -> Result<Option<u64>, VmmError> {
        self.lease.atomic_ram(pa, op, operand, compare, bytes)
    }
    fn exclusive_monitor(&self) -> Option<&Arc<ExclusiveMonitor>> {
        Some(&self.monitor)
    }
}

#[test]
fn r3_01_three_interpreter_hw_lse_aba_invalidates_stxr() {
    let layout = MemoryLayout::macos_q35();
    let mem = Arc::new(GuestMemoryManager::new_ram(layout, 0x10_0000).unwrap());
    let base = 0u64;
    let target = base + 0x8000;
    mem.write_gpa(Gpa(target), &0u64.to_le_bytes()).unwrap();
    let monitor = ExclusiveMonitor::shared(3);
    let hub = TlbiBroadcast::shared();
    monitor.attach_tlbi(hub.clone());

    let mk = |vcpu: u16, pc: u64, words: &[u32], x1: u64, x2: u64| {
        write_words(&mem, pc, words);
        let plat = SharedLease {
            lease: LeasedRam::new(&mem, Gpa(base), 0x10_0000).unwrap(),
            monitor: monitor.clone(),
        };
        let mut vm =
            Interpreter::new(default_macos_config(), TranslationMode::SoftTlb, plat, vcpu).unwrap();
        let mut s = CpuState {
            pc,
            ..CpuState::default()
        };
        s.x[1] = x1;
        s.x[2] = x2;
        vm.replace_state(s).unwrap();
        vm
    };

    // vCPU 0: LDXR x0, [x1]; STXR w3, x2, [x1]
    let mut v0 = mk(0, base, &[0xc85f_7c20, 0xc803_7c22], target, 0x99);
    // vCPU 1: SWPAL x2, x0, [x1] (0 -> 1)
    let mut v1 = mk(1, base + 0x1000, &[0xf8e2_8020], target, 1);
    // vCPU 2: SWPAL x2, x0, [x1] (1 -> 0)
    let mut v2 = mk(2, base + 0x2000, &[0xf8e2_8020], target, 0);

    assert_eq!(v0.run(1).unwrap().retired, 1);
    assert_eq!(v0.state().x[0], 0);
    let reservation_epoch = hub.epoch();
    assert_eq!(v1.run(1).unwrap().retired, 1);
    assert_eq!(v1.state().x[0], 0);
    let mut seen = [0u8; 8];
    mem.read_gpa(Gpa(target), &mut seen).unwrap();
    assert_eq!(u64::from_le_bytes(seen), 1);
    assert_eq!(v2.run(1).unwrap().retired, 1);
    assert_eq!(v2.state().x[0], 1);
    assert_eq!(hub.epoch(), reservation_epoch);
    assert_eq!(v0.run(1).unwrap().retired, 1);
    assert_eq!(v0.state().x[3], 1, "ABA SWP must invalidate STXR");
    mem.read_gpa(Gpa(target), &mut seen).unwrap();
    assert_eq!(u64::from_le_bytes(seen), 0);

    // Phased 3-thread barrier ABA check: LDXR(0) -> SWP1(0->1) -> SWP2(1->0) -> STXR == 1.
    let b_ldxr = Arc::new(std::sync::Barrier::new(3));
    let b_w1 = Arc::new(std::sync::Barrier::new(3));
    let b_w2 = Arc::new(std::sync::Barrier::new(3));
    let mut handles = Vec::new();
    for tid in 0..3u16 {
        let m = mem.clone();
        let mon = monitor.clone();
        let (p0, p1, p2) = (b_ldxr.clone(), b_w1.clone(), b_w2.clone());
        let pc = base + u64::from(tid) * 0x1000;
        handles.push(std::thread::spawn(move || {
            let plat = SharedLease {
                lease: LeasedRam::new(&m, Gpa(base), 0x10_0000).unwrap(),
                monitor: mon,
            };
            let mut vm =
                Interpreter::new(default_macos_config(), TranslationMode::SoftTlb, plat, tid)
                    .unwrap();
            let mut s = CpuState {
                pc,
                ..CpuState::default()
            };
            s.x[1] = target;
            s.x[2] = match tid {
                0 => 0x99,
                1 => 1,
                _ => 0,
            };
            vm.replace_state(s).unwrap();
            match tid {
                0 => {
                    assert_eq!(vm.run(1).unwrap().retired, 1); // LDXR observes 0
                    p0.wait();
                    p1.wait();
                    p2.wait();
                    assert_eq!(vm.run(1).unwrap().retired, 1); // STXR must fail with status 1
                    vm.state().x[3]
                }
                1 => {
                    p0.wait();
                    assert_eq!(vm.run(1).unwrap().retired, 1); // SWP 0 -> 1
                    p1.wait();
                    p2.wait();
                    0
                }
                _ => {
                    p0.wait();
                    p1.wait();
                    assert_eq!(vm.run(1).unwrap().retired, 1); // SWP 1 -> 0
                    p2.wait();
                    0
                }
            }
        }));
    }
    let stxr_status = handles.remove(0).join().unwrap();
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(stxr_status, 1, "phased 3-thread ABA SWP must fail STXR");
    mem.read_gpa(Gpa(target), &mut seen).unwrap();
    assert_eq!(u64::from_le_bytes(seen), 0);
    assert_eq!(monitor.active_flag().load(Ordering::SeqCst), 0);
}

#[test]
fn r3_02_leased_ram_and_guest_memory_fetches_do_not_tear() {
    let layout = MemoryLayout::macos_q35();
    let mem = Arc::new(GuestMemoryManager::new_ram(layout, 0x1_0000).unwrap());
    let base = 0u64;
    let code_pa = base + 0x1000;
    let w0 = 0xd280_0000u32; // movz x0, #0x0000
    let w1 = 0xd29f_ffe0u32; // movz x0, #0xffff
    let slice = mem.pin_range(Gpa(code_pa), 8).unwrap();
    slice.store_u32_release(0, w0).unwrap();
    slice.store_u32_release(4, 0xd503_201f).unwrap();

    let done = Arc::new(AtomicBool::new(false));
    let done_w = done.clone();
    let mem_w = mem.clone();
    let writer = std::thread::spawn(move || {
        let s = mem_w.pin_range(Gpa(code_pa), 4).unwrap();
        let mut flip = false;
        while !done_w.load(Ordering::Relaxed) {
            s.store_u32_release(0, if flip { w1 } else { w0 }).unwrap();
            flip = !flip;
        }
    });

    let mut lease_vm = Interpreter::new(
        default_macos_config(),
        TranslationMode::SoftTlb,
        LeasedRam::new(&mem, Gpa(base), 0x1_0000).unwrap(),
        0,
    )
    .unwrap();
    for _ in 0..20_000 {
        let mut s = CpuState {
            pc: code_pa,
            ..CpuState::default()
        };
        s.x[0] = 0xdead;
        lease_vm.replace_state(s).unwrap();
        assert_eq!(lease_vm.run(1).unwrap().retired, 1);
        let got = lease_vm.state().x[0];
        assert!(got == 0 || got == 0xffff, "torn LeasedRam fetch: {got:#x}");
    }

    let mut ref_vm = Interpreter::new(
        default_macos_config(),
        TranslationMode::SoftTlb,
        mem.as_ref(),
        0,
    )
    .unwrap();
    for _ in 0..20_000 {
        let mut s = CpuState {
            pc: code_pa,
            ..CpuState::default()
        };
        s.x[0] = 0xdead;
        ref_vm.replace_state(s).unwrap();
        assert_eq!(ref_vm.run(1).unwrap().retired, 1);
        let got = ref_vm.state().x[0];
        assert!(
            got == 0 || got == 0xffff,
            "torn &GuestMemory fetch: {got:#x}"
        );
    }

    done.store(true, Ordering::Release);
    writer.join().unwrap();
}

#[test]
fn r3_03_smp_shutdown_clears_exclusive_after_join() {
    for (kind, fn_id, expect) in [
        (
            SmpEngineKind::Interpreter,
            0x8400_0008u64,
            ExitReason::SystemOff,
        ),
        (SmpEngineKind::Jit, 0x8400_0008u64, ExitReason::SystemOff),
        (
            SmpEngineKind::Interpreter,
            0x8400_0009u64,
            ExitReason::SystemReset,
        ),
        (SmpEngineKind::Jit, 0x8400_0009u64, ExitReason::SystemReset),
    ] {
        let machine = build_machine(TEST_RAM_MIB, 2);
        let mut sec = Asm::new();
        sec.mov_imm(1, DATA_PA);
        sec.label("arm");
        sec.emit(0xc85f_7c22); // ldxr x2, [x1]
        sec.b("arm");

        let mut bsp = Asm::new();
        bsp.mov_imm(0, 0xC400_0003);
        bsp.mov_imm(1, 1);
        bsp.mov_imm(2, SEC_ENTRY_PA);
        bsp.mov_imm(3, 0);
        bsp.hvc(0);
        bsp.mov_imm(4, 200);
        bsp.label("delay");
        bsp.sub_imm(4, 4, 1);
        bsp.cbnz(4, "delay", true);
        bsp.mov_imm(0, fn_id);
        bsp.hvc(0);

        write_words(machine.memory(), ENTRY_PA, &bsp.finish());
        write_words(machine.memory(), SEC_ENTRY_PA, &sec.finish());
        let out = Arm64SmpRunner::new(&machine, kind)
            .run(machine.initial_cpu_state(), 200_000)
            .unwrap();
        assert_eq!(out.vcpus[0].reason, expect);
        assert_eq!(
            machine.monitor().active_flag().load(Ordering::SeqCst),
            0,
            "reservation survived SMP {expect:?} on {kind:?}"
        );
    }
}

#[test]
fn r3_08_ic_ivau_propagates_host_error_and_guest_fault() {
    struct FaultBus {
        bus: Bus,
        host_err: bool,
        broadcasts: Arc<AtomicU64>,
    }
    impl Platform for FaultBus {
        fn read(&mut self, gpa: Gpa, bytes: &mut [u8]) -> Result<BusAccessResult, VmmError> {
            if self.host_err && gpa.0 == 0x8000 + 0x80 * 8 {
                return Err(VmmError::Device("injected table-walk failure".into()));
            }
            self.bus.read(gpa, bytes)
        }
        fn write(&mut self, gpa: Gpa, bytes: &[u8]) -> Result<BusAccessResult, VmmError> {
            self.bus.write(gpa, bytes)
        }
        fn ic_broadcast(&self, _pa: Option<u64>) {
            self.broadcasts.fetch_add(1, Ordering::Relaxed);
        }
    }

    let mk = |host_err: bool| {
        let mut bus = Bus::new(0x1_0000);
        bus.ram[0x4000..0x4008].copy_from_slice(&0x8003u64.to_le_bytes());
        bus.ram[0x8000..0x8008].copy_from_slice(&0x0703u64.to_le_bytes());
        put_words(&mut bus, 0, &[0xd50b_7521]); // ic ivau, x1
        let bcast = Arc::new(AtomicU64::new(0));
        let mut vm = Interpreter::new(
            default_macos_config(),
            TranslationMode::Uncached,
            FaultBus {
                bus,
                host_err,
                broadcasts: bcast.clone(),
            },
            0,
        )
        .unwrap();
        let mut s = CpuState::default();
        s.x[1] = 0x20_0000;
        s.sys.mair_el1 = 0xff;
        s.sys.tcr_el1 = (2u64 << 32) | (1 << 30) | (28 << 16) | (2 << 14) | (3 << 12) | 28;
        s.sys.ttbr0_el1 = 0x4000;
        s.sys.sctlr_el1 = 1;
        s.sys.vbar_el1 = 0x6000;
        vm.replace_state(s).unwrap();
        (vm, bcast)
    };

    let (mut vm_host, bcast_host) = mk(true);
    assert!(matches!(vm_host.step(), Err(VmmError::Device(_))));
    assert_eq!(bcast_host.load(Ordering::Relaxed), 0);

    let (mut vm_fault, bcast_fault) = mk(false);
    assert_eq!(
        vm_fault.step().unwrap(),
        fyrun_arm64::StepOutcome::Exception
    );
    assert_eq!(bcast_fault.load(Ordering::Relaxed), 0);
    assert_eq!(vm_fault.state().sys.esr_el1 >> 26, 0x25);
}
