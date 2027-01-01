#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]

use crate::common::{Bus, LeaseBus};
use fyrun_arm64::{atomic::ExclusiveMonitor, *};
use fyrun_jit::*;
use fyrun_types::{BusAccessResult, Gpa, PauthPolicy, VmmError};
use std::sync::{
    Arc, Barrier,
    atomic::{AtomicU32, Ordering},
};

mod guarded_lse;
mod lse_widths;
mod up_store;

const DATA: u64 = 4096;
const LDXR: u32 = 0xc85f_7c20; // X0,[X1]
const STXR: u32 = 0xc803_7c22; // W3,X2,[X1]
const CLREX: u32 = 0xd503_3f5f;
const BACK: u32 = 0x17ff_fffe;
const VADD: u32 = 0x4ea1_8400;
const INC: u32 = 0x9100_0400;
const SUBS: u32 = 0xf100_0442;
const BNE: u32 = 0x54ff_ff81;

fn put(bus: &mut Bus, pc: usize, words: &[u32]) {
    for (out, word) in bus.ram[pc..].as_chunks_mut::<4>().0.iter_mut().zip(words) {
        out.copy_from_slice(&word.to_le_bytes());
    }
}

fn state() -> CpuState {
    let mut s = CpuState::default();
    s.x[1] = DATA;
    s.x[2] = 0xfedc_ba98_7654_3210;
    s.x[3] = 99;
    s.sys.cpacr_el1 = 3 << 20;
    s.v = std::array::from_fn(|i| u128::from_le_bytes([i as u8 + 1; 16]));
    s
}

fn diff(bus: &Bus, cpu: CpuState, n: u64) -> Tier1JitEngine<LeaseBus> {
    let mut cfg = default_macos_config();
    cfg.pauth_policy = PauthPolicy::NullCompat;
    let mut vm =
        Interpreter::new_with_pauth(cfg, TranslationMode::SoftTlb, bus.clone(), 0).unwrap();
    let mut jit = Tier1JitEngine::with_arena(cfg, LeaseBus::from_bus(bus), 0, 65536).unwrap();
    vm.replace_state(cpu.clone()).unwrap();
    jit.replace_state(cpu).unwrap();
    assert_eq!(vm.run(n).unwrap(), jit.run(n).unwrap());
    assert_eq!(vm.state(), jit.state());
    assert_eq!(vm.platform().ram, jit.platform().to_bytes());
    jit
}

#[test]
fn exclusive_widths_ordering_clear_and_faults() {
    for size in 0..4 {
        for order in [0, 1 << 15] {
            let ld = (LDXR & 0x3fff_ffff) | size << 30 | order;
            let st = (STXR & 0x3fff_ffff) | size << 30 | order;
            let mut bus = Bus::new(8192);
            bus.ram[4096..4104].fill(0x81);
            put(&mut bus, 0, &[ld, st, ld, st, ld, CLREX, st]);
            let jit = diff(&bus, state(), 7);
            assert_eq!(jit.state().x[3], 1);
            assert_eq!((jit.stats().slow_steps, jit.stats().fast_hits), (1, 5));
            for (offset, sp) in [(1, false), (8, true)] {
                if size == 0 && !sp {
                    continue;
                }
                for op in [ld, st] {
                    let mut s = state();
                    s.x[4] = DATA + offset;
                    s.sp_el1 = s.x[4];
                    s.sys.sctlr_el1 |= 8;
                    let rn = if sp { 31 } else { 4 };
                    put(&mut bus, 0, &[ld, (op & !0x3e0) | rn << 5]);
                    let jit = diff(&bus, s, 2);
                    assert_eq!(jit.state().sys.elr_el1, 4);
                    assert_eq!(jit.stats().slow_steps, 2);
                }
            }
        }
    }
}

#[test]
fn exception_return_discards_native_reservation() {
    let mut bus = Bus::new(8192);
    put(&mut bus, 0, &[LDXR, STXR, LDXR, 0xd400_0001, STXR]); // SVC resumes at STXR
    put(&mut bus, 0x200, &[0xd69f_03e0]); // ERET
    let jit = diff(&bus, state(), 6);
    assert_eq!(jit.state().pc, 20);
    assert_eq!(jit.state().x[3], 1);
    assert_eq!(jit.state().sys.elr_el1, 16);
}

#[test]
fn lse_sequence_rechecks_a_replaced_base() {
    let mut bus = Bus::new(8192);
    bus.ram[4096..4104].copy_from_slice(&(DATA + 64).to_le_bytes());
    // Warm the page, swap into the base register, then increment the new address.
    put(&mut bus, 0, &[0xf83f_003f, 0xf822_8021, 0xf822_0023]);
    let jit = diff(&bus, state(), 3);
    assert_eq!((jit.state().x[1], jit.state().x[3]), (DATA + 64, 0));
}

#[test]
fn pinned_loops_every_tail_and_early_exit() {
    let alu = [
        [0x8b04_0063, 0xca03_0084, 0x8b06_00a5, 0xcb05_00c6],
        [0x9100_0463, 0xca03_00a5, 0x8b06_0084, 0x9100_0cc6],
    ];
    let neon = [
        [0x4ea1_8400, 0x6e20_1c21, 0x4ea3_8442, 0x6e22_1c63],
        [0x4ea2_8400, 0x6e21_1c42, 0x4ea3_8421, 0x6e20_1c03],
    ];
    for body in [
        alu.as_flattened(),
        neon.as_flattened(),
        [[0xd503_233f, 0xd503_23bf]; 4].as_flattened(),
    ] {
        let mut bus = Bus::new(8192);
        put(&mut bus, 0, body);
        put(&mut bus, 32, &[0xf100_0442, 0x54ff_fee1, 0x1400_0000]);
        for n in [1, 3, 7, 10, 11, 20, 119, 120, 121, 239, 240, 241, 1250] {
            let jit = diff(&bus, state(), n);
            assert_eq!(jit.stats().native_retired, n);
            if n % 10 == 0 {
                assert_eq!(jit.stats().chained_transitions, n / 10 - 1);
            }
        }
        for i in 1..=25 {
            let mut s = state();
            s.x[2] = i;
            let jit = diff(&bus, s, 300);
            assert_eq!(jit.state().pc, 40);
            assert_eq!(jit.state().pstate.nzcv, 6);
        }
    }
    for branch in [
        0x17ff_ffff,
        0xb5ff_ffe0,
        0xb4ff_ffe1,
        0x3707_ffe1,
        0x3607_ffe1,
    ] {
        let mut bus = Bus::new(8192);
        put(&mut bus, 0, &[0x9100_0400, branch, 0x1400_0000]);
        diff(&bus, state(), 407);
    }
}

#[test]
fn device_loop_preserves_code_and_replays_each_write_once() {
    let mut bus = Bus::new(8192);
    let mut s = state();
    s.x[1] = 0x0900_0000;
    put(&mut bus, 0, &[INC, 0xb900_0020, BACK]);
    let jit = diff(&bus, s, 300);
    assert_eq!(jit.platform().uart, (1..=100).collect::<Vec<_>>());
    assert_eq!(jit.stats().slow_steps, 100);
    assert!(jit.stats().compiled_blocks < 5);
}

#[test]
fn high_vector_registers_and_cold_spills() {
    let mut words: Vec<u32> = (0..13)
        .map(|i| 0x4ea0_8400 | i | (i << 5) | ((i + 1) % 13) << 16)
        .collect();
    words.extend([0x9100_0400, 0x17ff_fff2]);
    let mut bus = Bus::new(8192);
    put(&mut bus, 0, &words);
    let mut jit = diff(&bus, state(), 360);
    let expected = diff(&bus, state(), 720);
    assert_eq!(jit.run_one_block_checking_xmm(360).unwrap(), (360, true));
    assert_eq!(jit.state(), expected.state());
    // Stores and loads may fault. Preserve the dirty prefix on the final iteration.
    put(&mut bus, 0, &[VADD, INC, 0xf840_8424, 0x17ff_fffd]);
    let mut s = state();
    s.x[1] = 8192 - 16;
    let fault = diff(&bus, s, 11);
    assert_eq!((fault.state().sys.elr_el1, fault.state().x[0]), (8, 3));
    assert_eq!(fault.state().sys.far_el1, 8192);
    // The first load of the third batch faults before any new definitions.
    // The back-edge values must be visible to the cold stub.
    put(&mut bus, 0, &[0xf840_8424, VADD, INC, SUBS, BNE]);
    put(&mut bus, 0x200, &[0x1400_0000]);
    let mut s = state();
    s.x[1] = 8192 - 72;
    let cold = diff(&bus, s, 120);
    assert_eq!(cold.state().x[0], 9);
    assert_eq!(cold.state().sys.far_el1, 8192);
    assert_eq!(cold.stats().fast_hits, 8);
    let mut s = state();
    s.sys.cpacr_el1 = 0;
    put(&mut bus, 0, &[0x9100_0400, 0x4ea1_8400, BACK]);
    put(&mut bus, 0x200, &[0x1400_0000]);
    let trapped = diff(&bus, s, 256);
    assert_eq!((trapped.state().sys.elr_el1, trapped.state().x[0]), (4, 1));
}

#[derive(Clone)]
struct Shared {
    bus: LeaseBus,
    monitor: Arc<ExclusiveMonitor>,
    hub: Arc<TlbiBroadcast>,
    irq: Arc<AtomicU32>,
}
impl Shared {
    fn new(bus: &Bus) -> Self {
        Self {
            bus: LeaseBus::from_bus(bus),
            monitor: ExclusiveMonitor::shared(4),
            hub: TlbiBroadcast::shared(),
            irq: Arc::default(),
        }
    }
    fn jit(&self, id: u16, s: CpuState) -> Tier1JitEngine<Self> {
        let mut jit =
            Tier1JitEngine::with_arena(default_macos_config(), self.clone(), id, 65536).unwrap();
        jit.replace_state(s).unwrap();
        jit
    }
}
impl Platform for Shared {
    fn read(&mut self, pa: Gpa, data: &mut [u8]) -> Result<BusAccessResult, VmmError> {
        self.bus.read(pa, data)
    }
    fn write(&mut self, pa: Gpa, data: &[u8]) -> Result<BusAccessResult, VmmError> {
        self.bus.write(pa, data)
    }
    fn is_ram_pa(&self, pa: Gpa, len: usize) -> bool {
        self.bus.is_ram_pa(pa, len)
    }
    fn exclusive_monitor(&self) -> Option<&Arc<ExclusiveMonitor>> {
        Some(&self.monitor)
    }
    fn tlbi_sync(&self) -> Option<&Arc<TlbiBroadcast>> {
        Some(&self.hub)
    }
    fn is_smp(&self) -> bool {
        true
    }
    fn irq_flag(&self, _: u16) -> Option<Arc<AtomicU32>> {
        Some(self.irq.clone())
    }
    fn pending_irq(&mut self, _: u16) -> Result<Option<u32>, VmmError> {
        Ok((self.irq.load(Ordering::Acquire) != 0).then_some(32))
    }
}
impl JitPlatform for Shared {
    fn ram(&self) -> Option<Ram<'_>> {
        self.bus.ram()
    }
}

#[test]
fn asynchronous_guard_spills_vectors_flags_pc_and_counts() {
    for irq in [false, true] {
        let mut b = Bus::new(8192);
        let store = 0xf900_0020;
        put(&mut b, 0, &[store, INC, VADD, store, SUBS, BNE]);
        let shared = Shared::new(&b);
        let mut s = state();
        s.pstate.daif = 0;
        s.v[0] = 0;
        s.v[1] = 1;
        s.x[2] = 1_000_000_000;
        let mut jit = shared.jit(0, s);
        jit.run(1).unwrap(); // warm the data page
        let n = std::thread::scope(|scope| {
            scope.spawn(|| {
                // Wait for a real guest store instead of guessing entry time.
                let mut reader = shared.bus.clone();
                let start = std::time::Instant::now();
                let mut data = [0; 8];
                loop {
                    assert!(reader.read_ram_scalar(Gpa(DATA), &mut data).unwrap());
                    if data != [0; 8] {
                        break;
                    }
                    assert!(start.elapsed().as_secs() < 10);
                    std::thread::yield_now();
                }
                if irq {
                    shared.irq.store(1, Ordering::Release);
                } else {
                    shared.hub.broadcast_tlbi(Invalidate::All, 0);
                }
            });
            let (n, preserved) = jit.run_one_block_checking_xmm(5_000_000_000).unwrap();
            assert!(preserved);
            n
        });
        assert!((20..5_000_000_000).contains(&n));
        assert_eq!(n % 20, 0);
        assert_eq!(jit.stats().chained_transitions, n / 5 - 1);
        assert_eq!(jit.state().x[0], n / 5);
        assert_eq!(jit.state().x[2], 1_000_000_000 - n / 5);
        assert_eq!(jit.state().v[0], u128::from(n / 5));
        assert_eq!((jit.state().pc, jit.state().pstate.nzcv), (4, 2));
        let out = jit.run(1).unwrap();
        assert_eq!(out.retired, u64::from(!irq));
        assert_eq!(jit.state().pc, if irq { 0x280 } else { 8 });
    }
}

#[test]
fn two_cpu_aba_and_disjoint_controls() {
    // The writer performs 0 -> 1 -> 0, with no reservation in the positive
    // control. A crossing pair uses the reserved word as its second element.
    for (writer, offset, invalidates) in [
        ([0xf900_0022, 0xf900_003f], 64, true),
        ([0x3900_0022, 0x3900_003f], 67, true),
        ([0xa900_083f, 0xa900_7c3f], 56, true),
        ([0xf822_803f, 0xf83f_803f], 64, true),
        ([0xf822_003f, 0xf824_003f], 64, true),
        ([0xc8a5_7c22, 0xc8a2_7c3f], 64, true),
        ([0xf900_0022, 0xf900_003f], 72, false),
        ([0xf900_0022, 0xf900_003f], 128, false),
        ([0xf822_803f, 0xf83f_803f], 4160, false),
    ] {
        let mut b = Bus::new(12288);
        put(&mut b, 0, &[LDXR, STXR, BACK]);
        put(&mut b, 64, &[writer[0], writer[1], BACK]);
        let shared = Shared::new(&b);
        let mut s = state();
        s.x[1] += 64;
        s.x[2] = 0;
        let mut a = shared.jit(0, s);
        let mut s = state();
        s.pc = 64;
        s.x[1] += offset;
        s.x[2] = 1;
        s.x[4] = u64::MAX;
        let mut w = shared.jit(1, s);
        w.enable_telemetry();
        w.run(3).unwrap();
        a.run(3).unwrap();
        assert_eq!(a.state().x[3], 0);
        let phase = Barrier::new(2);
        std::thread::scope(|scope| {
            let phase = &phase;
            let handle = scope.spawn(move || {
                let before = w.stats();
                for _ in 0..64 {
                    phase.wait();
                    w.run(3).unwrap();
                    phase.wait();
                }
                let after = w.stats();
                (
                    after.slow_steps - before.slow_steps,
                    after.native_entries - before.native_entries,
                )
            });
            let mut failures = 0;
            for _ in 0..64 {
                a.run(1).unwrap();
                phase.wait();
                phase.wait();
                a.run(2).unwrap();
                failures +=
                    u64::from(a.state().x[3] != u64::from(invalidates) || a.state().x[0] != 0);
            }
            let (exits, entries) = handle.join().unwrap();
            assert_eq!(failures, 0, "{writer:x?}");
            if matches!(decode(writer[0]), Ok(Instruction::Atomic(_))) {
                // Even the same-PA ABA pair must finish in one entry per run.
                assert_eq!((exits, entries), (0, 64), "{writer:x?}");
            } else if offset == 128 {
                assert_eq!(exits, 0);
            }
        });
        assert_eq!(a.stats().slow_steps, 1);
        assert_eq!(shared.monitor.active_flag().load(Ordering::SeqCst), 0);
    }
}

#[test]
fn four_cpu_exact_tickets_and_private_transactions() {
    let n = 10_000u64;
    let mut b = Bus::new(6 * 4096);
    put(
        &mut b,
        0,
        &[
            0xf825_0086,
            0x8b06_0210, // LDADD and sum every returned ticket
            0xc8a7_7d45,
            0xf83f_8148,
            0x8b08_0231, // CAS; SWP; ADD
            0xc85f_fd89,
            0x9100_0529,
            0xc80b_fd89, // LDAXR; ADD; STLXR
            0xf100_05ef,
            0x54ff_fee1,
        ],
    );
    // Each core reserves its own word, then invalidates its neighbour's
    // reservation by storing the unchanged value before any STXR.
    put(&mut b, 40, &[0xc85f_7da0, 0xf900_01df, 0xc803_7da2]);
    let shared = Shared::new(&b);
    let start = Barrier::new(4);
    let total = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..4)
            .map(|id| {
                let mut s = state();
                s.x[4] = DATA;
                s.x[5] = 1;
                s.x[10] = DATA * (2 + u64::from(id));
                s.x[12] = s.x[10] + 64;
                s.x[13] = s.x[10] + 128;
                s.x[14] = DATA * (2 + u64::from((id + 1) % 4)) + 128;
                s.x[15] = n;
                let mut jit = shared.jit(id, s);
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    let out = jit.run(n * 10);
                    let ld = jit.run(1);
                    start.wait();
                    let str_result = jit.run(1);
                    start.wait();
                    assert_eq!(out.unwrap().retired, n * 10);
                    assert_eq!(ld.unwrap().retired, 1);
                    assert_eq!(str_result.unwrap().retired, 1);
                    assert_eq!(jit.run(1).unwrap().retired, 1);
                    assert_eq!(jit.state().x[3], 1);
                    let x = jit.state().x;
                    assert_eq!((x[7], x[8], x[9], x[11], x[17]), (0, 1, n, 0, n));
                    assert!(jit.stats().fast_hits > n * 4);
                    x[16]
                })
            })
            .collect();
        threads.into_iter().map(|t| t.join().unwrap()).sum::<u64>()
    });
    assert_eq!(total, 4 * n * (4 * n - 1) / 2);
    let ram = shared.bus.to_bytes();
    assert_eq!(&ram[4096..4104], &(4 * n).to_le_bytes());
    for i in 2..6 {
        assert_eq!(&ram[i * 4096..i * 4096 + 8], &[0; 8]);
        assert_eq!(&ram[i * 4096 + 64..i * 4096 + 72], &n.to_le_bytes());
    }
}

#[test]
fn racing_ldadd_and_exclusive_writers_account_for_every_increment() {
    let n = 10_000u64;
    let mut b = Bus::new(8192);
    // Increment under LDXR/STXR and accumulate failures in X4.
    let exclusive = [LDXR, 0x9100_0402, STXR, 0x8b03_0084, 0x17ff_fffc];
    put(&mut b, 0, &exclusive);
    put(&mut b, 64, &[0xf822_003f, 0x17ff_ffff]); // LDADD X2,XZR,[X1]
    let shared = Shared::new(&b);
    let start = &Barrier::new(4);
    let failures = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..4)
            .map(|id| {
                let mut s = state();
                s.x[2] = 1;
                s.pc = if id < 2 { 0 } else { 64 };
                let mut jit = shared.jit(id, s);
                scope.spawn(move || {
                    start.wait();
                    jit.run(n * if id < 2 { 5 } else { 2 }).unwrap();
                    jit.state().x[4]
                })
            })
            .collect();
        workers.into_iter().map(|t| t.join().unwrap()).sum::<u64>()
    });
    let ram = shared.bus.to_bytes();
    assert_eq!(&ram[4096..4104], &(4 * n - failures).to_le_bytes());
}

#[test]
fn reservation_replacement_rollback_and_sparse_ids() {
    let m = ExclusiveMonitor::new(2);
    for id in [0, 1, 37] {
        m.record_with(id, 4096, 8, || Ok::<_, ()>(id as u64))
            .unwrap()
            .unwrap();
    }
    let count = m.active_flag();
    assert_eq!(count.load(Ordering::SeqCst), 3);
    assert_eq!(m.record_with(0, 8192, 8, || Err(42)).unwrap(), Err(42));
    m.record_with(1, 8192, 8, || Ok::<_, ()>(9))
        .unwrap()
        .unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 3);
    m.clear_overlapping(4095, 2).unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert_eq!(m.try_store(1, 8192, 8, Err).unwrap(), Err(9));
    assert_eq!(count.load(Ordering::SeqCst), 0);
}
