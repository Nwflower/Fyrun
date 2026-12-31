#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]

use crate::common::{Bus, LeaseBus};
use crate::common::{DATA_PA, ENTRY_PA, build_machine, read_u64, write_words};
use fyrun_arm64::*;
use fyrun_jit::*;
use std::time::{Duration, Instant};

fn image(words: &[u32]) -> Bus {
    let mut bus = Bus::new(16384);
    for (slot, word) in bus.ram.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        slot.copy_from_slice(&word.to_le_bytes());
    }
    bus
}

fn compare(
    words: &[u32],
    cpu: CpuState,
    budget: u64,
    policy: PauthPolicy,
) -> (CpuState, JitStats, Duration, Duration) {
    let config = Arm64ExecConfig {
        pauth_policy: policy,
        ..default_macos_config()
    };
    let bus = image(words);
    let mut jit = Tier1JitEngine::with_arena(config, LeaseBus::from_bus(&bus), 0, 65536).unwrap();
    let mut vm = Interpreter::new_with_pauth(
        config,
        TranslationMode::SoftTlb,
        LeaseBus::from_bus(&bus),
        0,
    )
    .unwrap();
    vm.replace_state(cpu.clone()).unwrap();
    jit.replace_state(cpu).unwrap();
    let start = Instant::now();
    let a = vm.run(budget).unwrap();
    let t = start.elapsed();
    let start = Instant::now();
    let b = jit.run(budget).unwrap();
    let u = start.elapsed();
    assert_eq!(a, b);
    assert_eq!(vm.state(), jit.state());
    assert_eq!(vm.platform().to_bytes(), jit.platform().to_bytes());
    (jit.state().clone(), jit.stats(), t, u)
}

fn report(name: &str, n: u64, t: Duration, u: Duration) {
    println!(
        "{name} retired={n} interp={:.4}ms jit={:.4}ms speedup={:.2}x",
        t.as_secs_f64() * 1000.,
        u.as_secs_f64() * 1000.,
        t.as_secs_f64() / u.as_secs_f64()
    );
}

fn contention(native: bool, n: u64) -> (Vec<CpuState>, Duration, u64) {
    let m = build_machine(16, 4);
    // LDADD ticket + sum, private CAS/SWP, private STR, counted back edge.
    let words = [
        0xf8250086, 0x8b060210, 0xc8a77d45, 0xf83f8148, 0x8b080231, 0xf9000545, 0xf10005ef,
        0x54ffff21,
    ];
    write_words(m.memory(), ENTRY_PA, &words);
    let ready = std::sync::Barrier::new(4);
    let start = Instant::now();
    let results = std::thread::scope(|scope| {
        let mut workers = Vec::new();
        for id in 0..4 {
            let bus = m.vcpu_platform(id).unwrap();
            let mut s = m.initial_cpu_state();
            s.pc = ENTRY_PA;
            s.x[4] = DATA_PA;
            s.x[5] = 1;
            s.x[10] = DATA_PA + 64 * (1 + u64::from(id));
            s.x[15] = n;
            let ready = &ready;
            workers.push(scope.spawn(move || {
                let cfg = default_macos_config();
                let steps = n * 8;
                if native {
                    let mut jit = Tier1JitEngine::with_arena(cfg, bus, id, 65536).unwrap();
                    jit.replace_state(s).unwrap();
                    ready.wait();
                    assert_eq!(jit.run(steps).unwrap().retired, steps);
                    (jit.state().clone(), jit.stats().fast_hits)
                } else {
                    let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, bus, id).unwrap();
                    vm.replace_state(s).unwrap();
                    ready.wait();
                    assert_eq!(vm.run(steps).unwrap().retired, steps);
                    (vm.state().clone(), 0)
                }
            }));
        }
        workers
            .into_iter()
            .map(|w| w.join().unwrap())
            .collect::<Vec<_>>()
    });
    let elapsed = start.elapsed();
    let tickets = n * 4;
    assert_eq!(read_u64(m.memory(), DATA_PA), tickets);
    assert_eq!(
        results.iter().map(|(s, _)| s.x[16]).sum::<u64>(),
        tickets * (tickets - 1) / 2
    );
    let mut hits = 0;
    let states = results
        .into_iter()
        .map(|(mut s, h)| {
            hits += h;
            assert_eq!(s.x[17], n);
            assert_eq!(read_u64(m.memory(), s.x[10]), 0);
            assert_eq!(read_u64(m.memory(), s.x[10] + 8), 1);
            // Only the ticket distribution depends on host scheduling.
            s.x[6] = 0;
            s.x[16] = 0;
            s
        })
        .collect();
    (states, elapsed, hits)
}

#[test]
fn quick_timing() {
    let n = if cfg!(debug_assertions) { 100 } else { 100_000 };
    for (name, body) in [
        (
            "IntAlu",
            &[
                0x8b040063, 0xca030084, 0x8b0600a5, 0xcb0500c6, 0x91000463, 0xca0300a5, 0x8b060084,
                0x91000cc6,
            ][..],
        ),
        (
            "NeonSimd",
            &[
                0x4ea18400, 0x6e201c21, 0x4ea38442, 0x6e221c63, 0x4ea28400, 0x6e211c42, 0x4ea38421,
                0x6e201c63,
            ],
        ),
        (
            "NeonAdvSimd",
            &[
                0x4e218402, 0x4e213403, 0x4e216c04, 0x6e216405, 0x4e210c06, 0x4e010047, 0x4e112ce8,
            ],
        ),
    ] {
        let mut s = CpuState::default();
        s.sys.cpacr_el1 = 3 << 20;
        s.x[2] = n;
        s.x[3..7].copy_from_slice(&[0x1357, 0x2468, 0x369c, 0x48ae]);
        s.v[0] = u128::from_le_bytes([127; 16]);
        s.v[1] = u128::from_le_bytes([1; 16]);
        let mut words = body.to_vec();
        words.push(0xf1000442);
        words.push(0x54000001 | (((-(words.len() as i32)) as u32 & 0x7ffff) << 5));
        let steps = n * words.len() as u64;
        let (cpu, stats, t, u) = compare(&words, s, steps, PauthPolicy::NullCompat);
        assert_eq!(stats.native_retired, steps);
        assert_eq!(cpu.x[2], 0);
        report(name, steps, t, u);
    }
    let n = n / 10;
    let (a, t, _) = contention(false, n);
    let (b, u, hits) = contention(true, n);
    assert_eq!(a, b);
    assert!(hits > n * 8, "expected native atomics and stores: {hits}");
    println!("SMP fast_hits={hits}");
    report("LseAtomicsSmp", n * 32, t, u);
}

fn diff(words: &[u32], s: CpuState, n: u64) -> (CpuState, JitStats) {
    let (s, h, _, _) = compare(words, s, n, PauthPolicy::NullCompat);
    (s, h)
}

#[test]
fn exact_prefix_budget_miss_and_fp_trap() {
    let mut words = [0x91000400; 65];
    words[18] = 0xf1000401;
    words[19] = 0xf9400043;
    words[20] = 0xf9400044;
    words[42] = 0x4ea18400;
    let mut s = CpuState::default();
    s.x[2] = 4096;
    for budget in [0, 1, 18, 19, 20, 21, 41, 42, 43] {
        let (out, stats) = diff(&words, s.clone(), budget);
        assert_eq!(
            stats.native_retired,
            budget - u64::from(budget >= 20) - u64::from(budget == 43)
        );
        if budget == 43 {
            assert_eq!(out.sys.elr_el1, 42 * 4);
        }
    }
    let (out, stats) = diff(&[0x91000400; 65], s, 65);
    assert_eq!((out.x[0], stats.compiled_blocks), (65, 2));
    for budget in [1, 2, 3, 4, 8, 9, 10, 97, 98] {
        let mut s = CpuState::default();
        s.x[2] = 1000;
        let (_, h) = diff(&[0x91000400, 0xf1000442, 0x54ffffc1], s, budget);
        assert_eq!(h.native_retired, budget);
    }
}

#[test]
fn fused_conditions_and_overwritten_flags() {
    for op in [0xf1000401, 0xb1000401, 0xea000001, 0x71000401] {
        for cond in 0..16 {
            for x in [0, 1, u64::MAX, 1 << 63, 0x7fffffff, (1 << 63) - 1] {
                let mut s = CpuState::default();
                s.x[0] = x;
                s.x[2] = 0x55;
                let csel = 0x9a820023 | (cond << 12);
                let branch = 0x54000040 | cond;
                for words in [
                    [op, csel, 0xf1000424, branch],
                    [op, branch, 0xd503201f, 0xd503201f],
                    [op, 0x91000400, 0xb1000401, csel],
                ] {
                    let (_, h) = diff(&words, s.clone(), if words[1] == branch { 2 } else { 4 });
                    assert_eq!(h.slow_steps, 0);
                }
            }
        }
    }
}

#[test]
fn tbl_mask_saturating_lanes_and_sticky_qc() {
    let mut s = CpuState::default();
    s.sys.cpacr_el1 = 3 << 20;
    s.v[0] = u128::from_le_bytes(std::array::from_fn(|i| i as u8 + 1));
    s.v[1] = u128::from_le_bytes([0, 1, 15, 16, 17, 31, 127, 128, 255, 15, 0, 2, 3, 4, 5, 6]);
    for w in [0x4e010002, 0x0e010000, 0x4e012002] {
        let (out, h) = diff(&[w], s.clone(), 1);
        assert_eq!(h.native_retired, 1);
        if w == 0x4e010002 {
            assert_eq!(&out.v[2].to_le_bytes()[..9], &[1, 2, 16, 0, 0, 0, 0, 0, 0]);
        }
    }
    for size in 0..3 {
        for form in [0, 1 << 30] {
            for kind in [0, 0x2000, 0x20000000, 0x20002000] {
                let w = 0x0e210c02 | size << 22 | form | kind;
                for (a, b) in [
                    (0, 0),
                    (u128::MAX, 1),
                    (0, 1),
                    (0x7fff_ffff_7fff_7f7f, 0x0000_0001_0001_0101),
                    (0x8000_0000_8000_8080, 1),
                    (u128::MAX << 64, 1 << 64),
                    (1 << 127, 1 << 96),
                ] {
                    s.v[0] = a;
                    s.v[1] = b;
                    s.fpsr = 0x11;
                    let (out, h) = diff(&[w], s.clone(), 1);
                    assert_eq!(h.native_retired, 1);
                    if a as u64 == 0 && b as u64 == 0 && form == 0 {
                        assert_eq!(out.fpsr, 0x11);
                    }
                }
            }
        }
    }
    s.v[0] = 0x7f;
    s.v[1] = 1;
    let (out, _) = diff(&[0x4e210c02, 0x4e212c03], s, 2);
    assert_eq!(out.fpsr, 0x08000011);
}

#[test]
fn impdef_sign_auth_corruption_strip_and_tbi() {
    let fast = PauthPolicy::ImpdefFast;
    for tagged in [false, true] {
        for op in 0..4 {
            let mut s = CpuState::default();
            s.sys.sctlr_el1 = (3 << 30) | (1 << 27) | (1 << 13);
            s.sys.tcr_el1 = 25 | (u64::from(tagged) << 37);
            s.x[0] = 0x1234abcd | if tagged { 0xa500000000000000 } else { 0 };
            s.x[1] = 0xabc;
            s.keys.ia = 0x1234_5678_9abc_def0_0000_0000_0000_0001;
            let pac = 0xdac10020 | op << 10;
            let aut = pac | 0x1000;
            let xpac = if op < 2 { 0xdac143e0 } else { 0xdac147e0 };
            let mut signed = compare(&[pac], s.clone(), 1, fast).0;
            assert_ne!(signed.x[0], s.x[0]);
            signed.pc = 0;
            for w in [aut, xpac] {
                assert_eq!(compare(&[w], signed.clone(), 1, fast).0.x, s.x);
            }
            signed.x[0] ^= 1 << 48;
            let error = (1 + u64::from(op & 1)) << if tagged { 53 } else { 61 };
            assert_eq!(compare(&[aut], signed, 1, fast).0.x[0], s.x[0] | error);
        }
    }
}

#[test]
fn lse_widths_cas_success_failure_and_unaligned_abort() {
    for w in [0, 1 << 30] {
        let mut s = CpuState::default();
        s.x[4] = 4096;
        s.x[5] = 1;
        s.x[7] = 0xffff_ffff_0000_0001;
        let words = [
            0xb8250086 | w,
            0x88a77c85 | w,
            0x88a67c85 | w,
            0xb83f8088 | w,
            0xb8250086 | w,
        ];
        let (out, h) = diff(&words, s.clone(), 5);
        assert_eq!(h.fast_hits, 4);
        assert_eq!(out.x[7], 1);
        s.x[4] += 1;
        let (out, _) = diff(&words, s, 1);
        assert_eq!(out.sys.esr_el1 & 63, 0x21);
    }
}

#[test]
fn ttbr0_reuses_physical_code_and_retags_data() {
    let mut bus = Bus::new(0x20000);
    let mut s = CpuState::default();
    s.sys.sctlr_el1 = 1;
    s.sys.tcr_el1 = (2 << 32) | (2 << 30) | (25 << 16) | 25;
    s.sys.mair_el1 = 0xff00;
    s.sys.ttbr0_el1 = (1 << 48) | 0x1000;
    s.x[1] = 4096;
    s.x[2] = s.sys.ttbr0_el1;
    s.x[3] = s.x[2] ^ ((2 << 48) | 0x5000);
    for root in [0x1000usize, 0x5000] {
        let data = 0x10000 + root;
        for (off, val) in [
            (root, root + 0x1003),
            (root + 4096, root + 0x2003),
            (root + 8192, 0x9487),
            (root + 8200, data | 0xc07),
            (data, root),
        ] {
            bus.ram[off..off + 8].copy_from_slice(&(val as u64).to_le_bytes());
        }
    }
    // LDR X0,[X1]; EOR X2,X2,X3; MSR TTBR0_EL1,X2; B 0
    bus.ram[0x9000..0x9010]
        .copy_from_slice(&image(&[0xf9400020, 0xca030042, 0xd5182002, 0x17fffffd]).ram[..16]);
    let cfg = default_macos_config();
    let mut jit = Tier1JitEngine::with_arena(cfg, LeaseBus::from_bus(&bus), 0, 65536).unwrap();
    let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, bus, 0).unwrap();
    vm.replace_state(s.clone()).unwrap();
    jit.replace_state(s).unwrap();
    for expected in [0x1000, 0x5000, 0x1000, 0x5000] {
        assert_eq!(vm.run(4).unwrap(), jit.run(4).unwrap());
        assert_eq!(vm.state(), jit.state());
        assert_eq!(jit.state().x[0], expected);
        assert_eq!(jit.stats().compiled_blocks, 3);
    }
}

#[test]
fn active_reservation_blocks_warm_native_writes_and_aba() {
    let m = build_machine(16, 2);
    // STR 1 / STR 0 / B -8. Warm the Fast-TLB before reserving.
    write_words(m.memory(), ENTRY_PA, &[0xf9000085, 0xf900009f, 0x17fffffe]);
    let mut s = m.initial_cpu_state();
    s.pc = ENTRY_PA;
    s.x[4] = DATA_PA;
    s.x[5] = 1;
    let mut jit = Tier1JitEngine::with_arena(
        default_macos_config(),
        m.vcpu_platform(0).unwrap(),
        0,
        65536,
    )
    .unwrap();
    jit.replace_state(s).unwrap();
    assert_eq!(jit.run(6).unwrap().retired, 6);
    assert!(jit.stats().fast_hits > 0);
    let mon = m.monitor();
    mon.record_with(1, DATA_PA, 8, || Ok::<_, ()>(read_u64(m.memory(), DATA_PA)))
        .unwrap()
        .unwrap();
    let before = jit.stats().slow_steps;
    assert_eq!(jit.run(3).unwrap().retired, 3);
    assert_eq!(jit.stats().slow_steps, before + 1);
    assert_eq!(read_u64(m.memory(), DATA_PA), 0);
    assert!(
        !mon.try_store(1, DATA_PA, 8, |_| Ok::<_, ()>(true))
            .unwrap()
            .unwrap()
    );
}

#[test]
fn independent_monitor_lines_do_not_serialize_and_crossing_range_invalidates() {
    use std::sync::mpsc;
    let m = atomic::ExclusiveMonitor::shared(2);
    m.record_with(0, 4096, 8, || Ok::<_, ()>(0))
        .unwrap()
        .unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::scope(|scope| {
        m.with_atomic(128, 8, || {
            scope.spawn(|| {
                m.with_atomic(192, 8, || Ok::<_, ()>(())).unwrap().unwrap();
                tx.send(()).unwrap();
            });
            rx.recv_timeout(Duration::from_secs(3))
        })
        .unwrap()
        .unwrap();
    });
    m.with_store(4095, 2, || Ok::<_, ()>(())).unwrap().unwrap();
    assert!(
        !m.try_store(0, 4096, 8, |_| Ok::<_, ()>(true))
            .unwrap()
            .unwrap()
    );
}

#[test]
fn pauth_helper_timing() {
    let mut s = CpuState::default();
    s.sys.sctlr_el1 = 1 << 31;
    s.sys.tcr_el1 = 25;
    s.x[0] = 0x1234abcd;
    s.x[1] = 0x54321;
    let n = if cfg!(debug_assertions) { 32 } else { 100_000 };
    s.x[2] = n;
    let run = |policy| {
        let (cpu, h, _, t) = compare(
            &[0xdac10020, 0xdac11020, 0xf1000442, 0x54ffffa1],
            s.clone(),
            4 * n,
            policy,
        );
        assert_eq!(cpu.x[0], s.x[0]);
        assert_eq!(h.native_retired, 4 * n);
        t
    };
    let full = run(PauthPolicy::FullQarma5);
    let fast = run(PauthPolicy::ImpdefFast);
    println!(
        "PAC/AUT ops={} FullQarma5={full:?} ImpdefFast={fast:?} speedup={:.2}x",
        2 * n,
        full.as_secs_f64() / fast.as_secs_f64()
    );
}
