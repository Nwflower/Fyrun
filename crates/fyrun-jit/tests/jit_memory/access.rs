#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]

use crate::common::{Bus, LeaseBus};
use fyrun_arm64::{atomic::ExclusiveMonitor, *};
use fyrun_jit::*;
use fyrun_types::{BusAccessResult, Gpa, VmmError};
use std::sync::{Arc, Barrier};

const DATA: u64 = 4096;
const LDR: u32 = 0xf940_0024; // X4,[X1]
const STR: u32 = 0xf900_0022; // X2,[X1]
const STP: u32 = 0xa900_0c22; // X2,X3,[X1]
const LDP: u32 = 0xa940_1424; // X4,X5,[X1]
const NEXT: u32 = 1 << 10; // scaled offset 1

fn put(bus: &mut Bus, addr: usize, words: &[u32]) {
    for (slot, word) in bus.ram[addr..].as_chunks_mut::<4>().0.iter_mut().zip(words) {
        slot.copy_from_slice(&word.to_le_bytes());
    }
}

fn cpu() -> CpuState {
    let mut s = CpuState {
        sp_el1: DATA + 128,
        ..Default::default()
    };
    s.x[1] = DATA;
    s.x[2] = 0x8765_4321_8000_8180;
    s.x[3] = 0x0123_4567_89ab_cdef;
    s
}

struct Diff {
    jit: Tier1JitEngine<LeaseBus>,
    vm: Interpreter<LeaseBus>,
}

impl Diff {
    fn new(s: CpuState, words: &[u32]) -> Self {
        let mut b = Bus::new(8192);
        put(&mut b, 0, words);
        Self::with_bus(s, &b)
    }
    fn with_bus(s: CpuState, b: &Bus) -> Self {
        let c = default_macos_config();
        let (l1, l2) = (LeaseBus::from_bus(b), LeaseBus::from_bus(b));
        let mut jit = Tier1JitEngine::with_arena(c, l1, 0, 65536).unwrap();
        let mut vm = Interpreter::new_with_pauth(c, TranslationMode::SoftTlb, l2, 0).unwrap();
        jit.replace_state(s.clone()).unwrap();
        vm.replace_state(s).unwrap();
        Self { jit, vm }
    }

    fn check(&self, a: RunOutcome, b: RunOutcome) {
        assert_eq!(a, b);
        assert_eq!(self.jit.state(), self.vm.state());
        assert_eq!(
            self.jit.platform().to_bytes(),
            self.vm.platform().to_bytes()
        );
    }

    fn run(&mut self, n: u64, hits: u64, misses: u64) -> u64 {
        let before = self.jit.stats();
        let a = self.vm.run(n).unwrap();
        let b = self.jit.run(n).unwrap();
        self.check(a, b);
        let after = self.jit.stats();
        assert_eq!(after.fast_hits - before.fast_hits, hits);
        assert_eq!(after.fast_misses - before.fast_misses, misses);
        b.retired
    }
}

#[test]
fn warm_scalar_and_pair_offsets_match_interpreter() {
    for code in [
        &[STR, LDR][..],
        &[STR | NEXT, LDR | NEXT],
        &[STP, STR | NEXT, LDR, LDP],
    ] {
        let mut image = Bus::new(8192);
        put(&mut image, 0, &[LDR]);
        put(&mut image, 4, code);
        let mut d = Diff::with_bus(cpu(), &image);
        d.run(1, 0, 1);
        let n = code.len() as u64;
        assert_eq!(d.run(n, n, 0), n);
        assert_eq!(d.jit.state().x[4], cpu().x[2]);

        let shared = Shared {
            bus: LeaseBus::from_bus(&image),
            monitor: ExclusiveMonitor::shared(2),
            hub: TlbiBroadcast::shared(),
        };
        let mut jit = Tier1JitEngine::with_arena(default_macos_config(), shared, 0, 65536).unwrap();
        jit.replace_state(cpu()).unwrap();
        jit.run(1).unwrap();
        let before = jit.stats();
        assert_eq!(jit.run(n).unwrap().retired, n);
        assert_eq!(jit.state(), d.vm.state());
        assert_eq!(jit.platform().bus.to_bytes(), d.vm.platform().to_bytes());
        assert!(jit.stats().fast_hits > before.fast_hits);
        assert_eq!(jit.stats().slow_steps, before.slow_steps);
    }
}

#[test]
fn exact_prefix_fallthrough_chains_budget_and_lse() {
    let mut d = Diff::new(cpu(), &[LDR; 65]);
    d.run(1, 0, 1);
    d.run(64, 64, 0);
    let mut d = Diff::new(cpu(), &[STR, LDR, STP, LDP, 0xf8e2_0026, LDR]); // LDADDAL X2,X6,[X1]
    assert_eq!(d.run(6, 5, 1), 6);
    for branch in [0x17ff_fffe, 0xb5ff_ffc1, 0xd61f_0000] {
        // B, CBNZ X1, BR X0
        let mut d = Diff::new(cpu(), &[STR, LDR, branch]);
        d.run(3, 1, 1);
        d.run(3002, 2002, 0);
        assert_eq!(d.jit.state().pc, 8);
        assert!(d.jit.stats().chained_transitions > 0);
    }
    let mut d = Diff::new(cpu(), &[LDR, LDR, 0xb500_0040, STR]); // CBNZ X0, not taken
    d.run(4, 2, 1);
}

#[test]
fn boundary_misses_and_precise_abort() {
    for tail in [LDR | NEXT, LDP, STP, 0xa840_1424, 0xa800_0c22] {
        let mut s = cpu();
        s.x[1] = DATA + 0xff8;
        let mut d = Diff::new(s, &[LDR, STR, LDR, tail]);
        assert_eq!(d.run(4, 2, 2), 3);
        assert_eq!(d.jit.state().sys.far_el1, 8192);
        assert_eq!(d.jit.state().sys.elr_el1, 12);
    }
    let mut d = Diff::new(cpu(), &[LDR, STR, 0xf840_1025, LDR]); // LDUR X5,[X1,#1]
    assert_eq!(d.run(3, 1, 2), 2);
    assert_eq!(d.jit.state().sys.far_el1, DATA + 1);
    let mut d = Diff::new(cpu(), &[LDR, STR, LDR, 0x3dc0_0020]); // FP disabled
    assert_eq!(d.run(4, 2, 1), 3);
    assert_eq!(d.jit.state().sys.elr_el1, 12);
}

#[test]
fn base_clobber_writeback_and_overlapping_signed_loads() {
    let mut s = cpu();
    s.x[0] = DATA;
    s.x[2] = DATA + 16;
    let mut d = Diff::new(s, &[STR | NEXT, STP | (4 << 15), 0xf940_0400, 0xf940_0801]);
    d.run(4, 3, 1);
    assert_eq!(d.jit.state().x[1], DATA + 16);
    let mut d = Diff::new(cpu(), &[LDR, STR, 0xf800_8c23, 0xf840_8424, LDR]); // pre +8, post +8
    d.run(5, 4, 1);
    assert_eq!(d.jit.state().x[1], DATA + 16);
    let mut d = Diff::new(
        cpu(),
        &[
            LDR,
            STP,
            STR | NEXT,
            LDP,
            0x39c0_0026,
            0x79c0_0027,
            0xb980_0028,
        ],
    );
    d.run(7, 6, 1);
    let x = d.jit.state().x;
    assert_eq!((x[4], x[5]), (x[2], x[2]));
    assert_eq!(
        (x[6], x[7], x[8]),
        (0xffff_ff80, 0xffff_8180, 0xffff_ffff_8000_8180)
    );
}

#[test]
fn mixed_run_cannot_write_through_a_code_translation() {
    let mut s = cpu();
    s.x[1] = 0;
    s.x[2] = 0x1400_0001_9100_1c00; // replace ADD #1 with ADD #7
    let mut d = Diff::new(s, &[0x9100_0400, 0x1400_0001, LDR, LDR, STR, 0x17ff_fffb]);
    let before = d.jit.stats().fast_invalidations;
    d.run(7, 1, 2);
    assert_eq!(d.jit.state().x[0], 8);
    assert!(d.jit.stats().fast_invalidations > before);
}

#[test]
fn reentry_refreshes_ram_even_when_window_and_code_are_identical() {
    struct Banks {
        active: std::cell::Cell<usize>,
        banks: [LeaseBus; 2],
    }
    impl Platform for Banks {
        fn read(&mut self, addr: Gpa, data: &mut [u8]) -> Result<BusAccessResult, VmmError> {
            self.banks[self.active.get()].read(addr, data)
        }
        fn write(&mut self, addr: Gpa, data: &[u8]) -> Result<BusAccessResult, VmmError> {
            self.banks[self.active.get()].write(addr, data)
        }
    }
    impl JitPlatform for Banks {
        fn ram(&self) -> Option<Ram<'_>> {
            self.banks[self.active.get()].ram()
        }
    }
    let mut image = Bus::new(8192);
    put(&mut image, 0, &[LDR, STR, 0x17ff_fffe]);
    let banks = Banks {
        active: std::cell::Cell::new(0),
        banks: std::array::from_fn(|i| {
            put(&mut image, DATA as usize, &[41 + i as u32]);
            LeaseBus::from_bus(&image)
        }),
    };
    let mut jit = Tier1JitEngine::with_arena(default_macos_config(), banks, 0, 65536).unwrap();
    jit.replace_state(cpu()).unwrap();
    jit.run(6).unwrap();
    let before = jit.stats();
    jit.platform().active.set(1);
    jit.run(3).unwrap();
    assert_eq!(jit.state().x[4], 42);
    assert_eq!(
        &jit.platform().banks[1].to_bytes()[4096..4104],
        &cpu().x[2].to_le_bytes()
    );
    assert_eq!(jit.stats().compiled_blocks, before.compiled_blocks);
    assert_eq!(jit.stats().fast_hits - before.fast_hits, 2);
}

struct Shared {
    bus: LeaseBus,
    monitor: Arc<ExclusiveMonitor>,
    hub: Arc<TlbiBroadcast>,
}

impl Platform for Shared {
    fn read(&mut self, addr: Gpa, data: &mut [u8]) -> Result<BusAccessResult, VmmError> {
        self.bus.read(addr, data)
    }
    fn write(&mut self, addr: Gpa, data: &[u8]) -> Result<BusAccessResult, VmmError> {
        self.bus.write(addr, data)
    }
    fn is_ram_pa(&self, addr: Gpa, len: usize) -> bool {
        self.bus.is_ram_pa(addr, len)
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
}

impl JitPlatform for Shared {
    fn ram(&self) -> Option<Ram<'_>> {
        self.bus.ram()
    }
}

#[test]
fn second_store_crosses_a_gate_after_a_native_prefix() {
    let mut image = Bus::new(8192);
    put(
        &mut image,
        0,
        &[LDR, STR, LDR, STP | (7 << 15), LDP | (7 << 15)],
    );
    let plat = Shared {
        bus: LeaseBus::from_bus(&image),
        monitor: ExclusiveMonitor::shared(2),
        hub: TlbiBroadcast::shared(),
    };
    let mut jit = Tier1JitEngine::with_arena(default_macos_config(), plat, 0, 65536).unwrap();
    jit.replace_state(cpu()).unwrap();
    assert_eq!(jit.run(5).unwrap().retired, 5);
    assert_eq!(&jit.state().x[4..6], &cpu().x[2..4]);
    assert_eq!(jit.stats().fast_hits, 3);
    assert_eq!(jit.stats().fast_misses, 2);
    assert_eq!(jit.state().pc, 20);
}

#[test]
fn descending_negative_offsets_and_mixed_width_aliases() {
    let mut s = cpu();
    s.x[1] += 128;
    let mut d = Diff::new(
        s,
        &[
            LDR,
            STR,
            0xf81f_8023, // STUR X3,[X1,#-8]
            0xf85f_8024, // LDUR X4,[X1,#-8]
            0x3900_0023,
            0x7940_0025, // STRB W3; LDRH W5
            0x7900_0423,
            0xb940_0026, // STRH W3,+2; LDR W6
        ],
    );
    d.run(8, 7, 1);
    let x = d.jit.state().x;
    assert_eq!((x[4], x[5], x[6]), (x[3], 0x81ef, 0xcdef_81ef));
}

#[test]
fn four_vcpu_exclusive_aba() {
    const ROUNDS: u64 = 2048;
    let mut image = Bus::new(8192);
    // Observers reserve the second element of STP and the separate STR line.
    put(&mut image, 0, &[0xc85f_fc20, 0xc803_fc22, 0x17ff_fffe]); // LDAXR; STLXR; B
    put(&mut image, 64, &[0xa900_0822, STR | (8 << 10), 0x17ff_fffe]); // STP X2,X2; STR X2,+64; B
    let bus = LeaseBus::from_bus(&image);
    let monitor = ExclusiveMonitor::shared(4);
    let hub = TlbiBroadcast::shared();
    let phase = Barrier::new(4);
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..4)
            .map(|id| {
                let plat = Shared {
                    bus: bus.clone(),
                    monitor: monitor.clone(),
                    hub: hub.clone(),
                };
                let phase = &phase;
                let mut samples = bus.clone();
                scope.spawn(move || {
                    let mut jit =
                        Tier1JitEngine::with_arena(default_macos_config(), plat, id, 65536)
                            .unwrap();
                    let mut s = cpu();
                    s.pc = if id < 2 { 0 } else { 64 };
                    s.x[1] += [8, 64, 0, 0][id as usize];
                    s.x[2] = u64::from(id == 2);
                    jit.replace_state(s).unwrap();
                    let mut bad = 0;
                    let mut matches = |value: u64| {
                        [DATA + 8, DATA + 64].into_iter().all(|addr| {
                            let mut bytes = [0; 8];
                            matches!(
                                samples.read(Gpa(addr), &mut bytes),
                                Ok(BusAccessResult::Handled)
                            ) && bytes == value.to_le_bytes()
                        })
                    };
                    let mut run = |n| match jit.run(n) {
                        Ok(r) if r.retired == n => Some((jit.state().x[0], jit.state().x[3])),
                        _ => None,
                    };
                    // Positive control prevents an always-failing STLXR from passing.
                    if id < 2 {
                        bad += u64::from(run(3) != Some((0, 0)));
                    }
                    phase.wait();
                    for _ in 0..ROUNDS {
                        if id < 2 {
                            bad += u64::from(run(1).is_none_or(|x| x.0 != 0));
                        }
                        phase.wait();
                        if id == 2 {
                            bad += u64::from(run(3).is_none() || !matches(1));
                        }
                        phase.wait();
                        if id == 3 {
                            bad += u64::from(run(3).is_none() || !matches(0));
                        }
                        phase.wait();
                        if id < 2 {
                            bad += u64::from(run(2) != Some((0, 1)));
                        }
                        phase.wait();
                    }
                    // Then race all four loops without phase barriers.
                    let staged = jit.stats();
                    let n = ROUNDS * 3;
                    assert_eq!(jit.run(n).unwrap().retired, n);
                    (id, bad, staged)
                })
            })
            .collect();
        for worker in workers {
            let (id, bad, stats) = worker.join().unwrap();
            assert_eq!(bad, 0, "vCPU {id}");
            if id == 3 {
                assert_eq!(stats.fast_hits, 2 * ROUNDS - 1);
            } else if id == 2 {
                assert_eq!(stats.fast_misses, 2 * ROUNDS);
            }
        }
    });
    assert_eq!(
        monitor
            .active_flag()
            .load(std::sync::atomic::Ordering::Acquire),
        0
    );
    println!(
        "4-vCPU ABA invalidations={} unexpected successes=0",
        2 * ROUNDS
    );
}

#[test]
fn mmu_unaligned_normal_ram_fast_path_parity() {
    let mut b = Bus::new(24576);
    put(&mut b, 0, &[0x7860_7854, STR, LDP, 0x17ff_fffd]);
    put(&mut b, 8192, &[12291]);
    put(&mut b, 12288, &[16387]);
    put(&mut b, 16384, &[0x703, 0, 0x1703]);
    let mut s = cpu();
    (s.sys.sctlr_el1, s.sys.mair_el1, s.sys.tcr_el1) = (1, 0xff, (2 << 32) | 25);
    (s.sys.ttbr0_el1, s.x[0], s.x[1], s.x[2]) = (8192, 1, DATA + 3, DATA + 1);
    let mut d = Diff::with_bus(s, &b);
    d.run(4, 2, 1);
    let slow0 = d.jit.stats().slow_steps;
    d.run(16, 12, 0);
    assert_eq!(d.jit.stats().slow_steps, slow0);
}

#[cfg(not(debug_assertions))]
#[test]
fn synthetic_release_kernels() {
    use std::time::Instant;
    for (name, ops) in [
        (
            "stack",
            [0xf900_03e2, 0xf900_07e3, 0xf940_03e4, 0xf940_07e5],
        ),
        (
            "stride",
            [STR, STR | (8 << 10), LDR | (16 << 10), LDR | (24 << 10)],
        ),
        ("pairs", [STP, STP | (2 << 15), LDP, LDP | (2 << 15)]),
    ] {
        let mut code = ops.to_vec();
        code.push(0x17ff_fffc);
        let mut d = Diff::new(cpu(), &code);
        d.run(5 * 1024, 4 * 1024 - 1, 1);
        let n = 500_000;
        let mut interp = [0; 5];
        let mut jit = [0; 5];
        let before = d.jit.stats();
        for i in 0..5 {
            let start = Instant::now();
            let a = d.vm.run(n).unwrap();
            interp[i] = start.elapsed().as_nanos();
            let start = Instant::now();
            let b = d.jit.run(n).unwrap();
            jit[i] = start.elapsed().as_nanos();
            d.check(a, b);
            assert_eq!(b.retired, n);
        }
        interp.sort_unstable();
        jit.sort_unstable();
        let hits = d.jit.stats().fast_hits - before.fast_hits;
        assert_eq!(hits, 4 * n);
        assert_eq!(d.jit.stats().slow_steps, before.slow_steps);
        println!(
            "synthetic {name} retired/sample={n} samples=5 interp_ns={} jit_ns={} speedup={:.2}x hits={hits} discrepancies=0",
            interp[2],
            jit[2],
            interp[2] as f64 / jit[2] as f64
        );
        assert!(jit[2] < interp[2]);
    }
}
