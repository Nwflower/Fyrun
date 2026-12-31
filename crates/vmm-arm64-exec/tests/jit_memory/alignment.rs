#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]

use crate::common::{Bus, LeaseBus};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use vmm_arm64_exec::atomic::ExclusiveMonitor;
use vmm_arm64_exec::jit::{JitPlatform, LeasedRam, Ram, Tier1JitEngine};
use vmm_arm64_exec::{CpuState, Interpreter, Platform, TranslationMode, default_macos_config};
use vmm_contracts::{AddressRangeKind, BusAccessResult, Gpa, MemoryLayout, MemoryProt, VmmError};
use vmm_core::memory::{AlignedBacking, GuestMemoryManager};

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
fn r5_03_mixed_width_fast_tlb_rejects_4byte_aligned_host_backing() {
    let layout = MemoryLayout::macos_q35();
    let mem = Arc::new(GuestMemoryManager::empty(layout).unwrap());
    let backing = Arc::new(AlignedBacking::allocate(0x4000).unwrap());
    // backing_slice_offset = 4: 4-byte aligned (LDR W ok), NOT 8-byte aligned (LDR/STR X MUST err).
    mem.map_region_slice(
        Gpa(0),
        backing,
        4,
        0x2000,
        AddressRangeKind::Ram,
        MemoryProt::RWX,
        false,
    )
    .unwrap();
    let words = [
        0xb940_0020u32, // ldr w0, [x1] (warms Fast-TLB if not alignment-gated!)
        0xf940_0022u32, // ldr x2, [x1] (MUST Err(MemoryMap)!)
    ];
    let store_words = [
        0xb940_0020u32, // ldr w0, [x1]
        0xf900_0022u32, // str x2, [x1] (MUST Err(MemoryMap), RAM unchanged!)
    ];
    for seq in [words, store_words] {
        let lease = LeasedRam::new(&mem, Gpa(0), 0x2000).unwrap();
        let mut init = CpuState::default();
        init.x[1] = 0x1038;
        init.x[2] = 0xdead_beef_cafe_babe;
        for (i, w) in seq.iter().enumerate() {
            lease.clone_write(i * 4, &w.to_le_bytes()).unwrap();
        }
        let orig = lease.read_u64_at(0x1038);

        let mut vm = Interpreter::new(
            default_macos_config(),
            TranslationMode::SoftTlb,
            LeasedRam::new(&mem, Gpa(0), 0x2000).unwrap(),
            0,
        )
        .unwrap();
        vm.replace_state(init.clone()).unwrap();
        assert_eq!(vm.run(1).unwrap().retired, 1);
        assert!(matches!(vm.step(), Err(VmmError::MemoryMap(_))));

        let mut jit = Tier1JitEngine::with_arena(
            default_macos_config(),
            LeasedRam::new(&mem, Gpa(0), 0x2000).unwrap(),
            0,
            65536,
        )
        .unwrap();
        jit.replace_state(init).unwrap();
        let res = jit.run(2);
        assert!(
            matches!(res, Err(VmmError::MemoryMap(_))),
            "JIT bypassed 8-byte host alignment guard: {res:?}"
        );
        assert_eq!(jit.stats().fast_hits, 0);
        assert_eq!(lease.read_u64_at(0x1038), orig);
    }
}

trait LeaseTestExt {
    fn clone_write(&self, off: usize, bytes: &[u8]) -> Result<(), VmmError>;
    fn read_u64_at(&self, off: usize) -> u64;
}

impl LeaseTestExt for LeasedRam {
    fn clone_write(&self, off: usize, bytes: &[u8]) -> Result<(), VmmError> {
        self.ram()
            .and_then(|r| match r {
                Ram::Lease(l) => Some(l.write(off, bytes)),
                _ => None,
            })
            .unwrap()
    }
    fn read_u64_at(&self, off: usize) -> u64 {
        let mut buf = [0u8; 8];
        self.ram()
            .and_then(|r| match r {
                Ram::Lease(l) => Some(l.read(off, &mut buf)),
                _ => None,
            })
            .unwrap()
            .unwrap();
        u64::from_le_bytes(buf)
    }
}

#[test]
fn r5_04_late_up_to_smp_flip_inside_final_ram_callback() {
    struct LateFlipBus {
        bus: LeaseBus,
        smp: Arc<AtomicBool>,
        ram_calls: Arc<AtomicU64>,
        flip_at: Arc<AtomicU64>,
        writes: Arc<AtomicU64>,
        monitor: Arc<ExclusiveMonitor>,
    }
    impl LateFlipBus {
        fn new(bus: &Bus) -> Self {
            Self {
                bus: LeaseBus::from_bus(bus),
                smp: Arc::new(AtomicBool::new(false)),
                ram_calls: Arc::new(AtomicU64::new(0)),
                flip_at: Arc::new(AtomicU64::new(0)),
                writes: Arc::new(AtomicU64::new(0)),
                monitor: ExclusiveMonitor::shared(2),
            }
        }
    }
    impl Platform for LateFlipBus {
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
    impl JitPlatform for LateFlipBus {
        fn ram(&self) -> Option<Ram<'_>> {
            let n = self.ram_calls.fetch_add(1, Ordering::AcqRel) + 1;
            let target = self.flip_at.load(Ordering::Acquire);
            if target != 0 && n == target {
                self.smp.store(true, Ordering::Release);
            }
            self.bus.ram()
        }
    }

    let mut bus = Bus::new(8192);
    put_words(&mut bus, 0, &[0xf900_0022, 0x17ff_ffff]); // str x2, [x1]; b -4
    let mut s = CpuState::default();
    s.x[1] = 0x1000;
    s.x[2] = 0x1234_5678;

    let warm_to_pc0 = |jit: &mut Tier1JitEngine<LateFlipBus>| {
        assert_eq!(jit.run(1).unwrap().retired, 1); // str misses Fast-TLB -> refill warms WRITE entry
        if jit.state().pc == 4 {
            assert_eq!(jit.run(1).unwrap().retired, 1); // b -4 returns pc to 0
        }
        assert_eq!(jit.state().pc, 0);
    };

    // 0) No-flip UP control: pre-warm Fast-TLB, then prove delta_hits == 1, delta_writes == 0,
    //    and XMM probe == Ok((1, true)).
    let ctrl_bus = LateFlipBus::new(&bus);
    let ctrl_writes = ctrl_bus.writes.clone();
    let mut ctrl = Tier1JitEngine::with_arena(default_macos_config(), ctrl_bus, 0, 65536).unwrap();
    ctrl.replace_state(s.clone()).unwrap();
    warm_to_pc0(&mut ctrl);
    let hits_before = ctrl.stats().fast_hits;
    let writes_before = ctrl_writes.load(Ordering::Relaxed);
    assert_eq!(ctrl.run(1).unwrap().retired, 1);
    assert_eq!(ctrl.stats().fast_hits - hits_before, 1);
    assert_eq!(ctrl_writes.load(Ordering::Relaxed) - writes_before, 0);
    assert_eq!(ctrl.run(1).unwrap().retired, 1); // b -4 returns pc to 0
    assert_eq!(ctrl.state().pc, 0);
    assert_eq!(ctrl.run_one_block_checking_xmm(1).unwrap(), (1, true));

    // 1) Ordinary dispatch with pre-warmed Fast-TLB: flip inside single ram() borrow (call #1)
    //    -> must abort native entry (delta_hits == 0) and route write through slow path (delta_writes == 1).
    let d_bus = LateFlipBus::new(&bus);
    let d_writes = d_bus.writes.clone();
    let d_calls = d_bus.ram_calls.clone();
    let d_flip = d_bus.flip_at.clone();
    let mut jit = Tier1JitEngine::with_arena(default_macos_config(), d_bus, 0, 65536).unwrap();
    jit.replace_state(s.clone()).unwrap();
    warm_to_pc0(&mut jit);
    let hits_before = jit.stats().fast_hits;
    let writes_before = d_writes.load(Ordering::Relaxed);
    d_calls.store(0, Ordering::Release);
    d_flip.store(1, Ordering::Release);
    assert_eq!(jit.run(1).unwrap().retired, 1);
    assert_eq!(jit.stats().fast_hits - hits_before, 0);
    assert_eq!(d_writes.load(Ordering::Relaxed) - writes_before, 1);

    // 2) XMM probe with pre-warmed Fast-TLB: flip inside final ram() borrow (call #2)
    //    -> Err(InvalidConfig) naming execution context change, delta_hits == 0.
    let p_bus = LateFlipBus::new(&bus);
    let p_calls = p_bus.ram_calls.clone();
    let p_flip = p_bus.flip_at.clone();
    let mut jit2 = Tier1JitEngine::with_arena(default_macos_config(), p_bus, 0, 65536).unwrap();
    jit2.replace_state(s).unwrap();
    warm_to_pc0(&mut jit2);
    let hits_before = jit2.stats().fast_hits;
    p_calls.store(0, Ordering::Release);
    p_flip.store(2, Ordering::Release);
    let probe = jit2.run_one_block_checking_xmm(1);
    assert!(
        matches!(&probe, Err(VmmError::InvalidConfig(msg)) if msg.contains("execution context")),
        "expected execution context change error, got {probe:?}"
    );
    assert_eq!(jit2.stats().fast_hits - hits_before, 0);
}
