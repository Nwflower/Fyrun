#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
use crate::common::{Bus, LeaseBus};
use PauthPolicy::*;
use fyrun_arm64::*;
use fyrun_jit::*;

const POLICIES: [PauthPolicy; 3] = [NullCompat, ImpdefFast, FullQarma5];

fn config(policy: PauthPolicy) -> Arm64ExecConfig {
    Arm64ExecConfig {
        pauth_policy: policy,
        ..default_macos_config()
    }
}

fn cpu() -> CpuState {
    let mut s = CpuState::default();
    s.sys.cpacr_el1 = 3 << 20;
    s.sys.sctlr_el1 = 0xc800_2000;
    s.sp_el1 = 0x1100;
    s.keys = PauthKeys {
        ia: 1,
        ib: 2,
        da: 3,
        db: 4,
        ga: u128::MAX - 4,
    };
    s.x[1] = 4096;
    s.x[2] = 0x8000_0080_8000_8080;
    s
}

fn image(words: &[u32]) -> Bus {
    let mut bus = Bus::new(12288);
    for (slot, w) in bus.ram.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        slot.copy_from_slice(&w.to_le_bytes());
    }
    bus
}

fn ticks() -> u64 {
    // SAFETY: LFENCE and RDTSC only serialize and sample the host timestamp counter.
    unsafe {
        core::arch::x86_64::_mm_lfence();
        let t = core::arch::x86_64::_rdtsc();
        core::arch::x86_64::_mm_lfence();
        t
    }
}

#[test]
fn mixed_arm64e() {
    const N: u64 = 16 * 2048;
    let words = [
        0xdac103fe, 0xdac12be5, // sign LR with SP and X5 with DA, zero modifier
        0x9adf3046, 0xf82004a7, // PACGA, LDRAA
        0xc89ffc22, 0xc8dffc23, 0xf8bfc024, 0xd9400028, // STLR, LDAR, LDAPR, LDAPUR
        0xf8223029, 0xf822202a, 0xf822402b, // LDSET, LDEOR, LDSMAX
        0x4c407020, 0x6e205801, 0x4e013802, // LD1, NOT, ZIP1
        0x4e219402, 0x4e31b843, 0x4c007022, 0xd65f0bff, // MLA, ADDV, ST1, RETAA
    ];
    for policy in POLICIES {
        let bus = image(&words);
        let cfg = config(policy);
        let mut jit = Tier1JitEngine::with_arena(cfg, LeaseBus::from_bus(&bus), 0, 65536).unwrap();
        let mut vm = Interpreter::new_with_pauth(cfg, TranslationMode::SoftTlb, bus, 0).unwrap();
        let mut s = cpu();
        s.x[5] = 4096;
        s.x[30] = 8;
        vm.replace_state(s.clone()).unwrap();
        jit.replace_state(s).unwrap();
        assert_eq!(jit.run(18).unwrap(), vm.run(18).unwrap());
        let before = jit.stats();
        let mut samples = [0; 5];
        for t in &mut samples {
            let start = ticks();
            let run = jit.run(N).unwrap();
            *t = ticks() - start;
            assert_eq!(run.retired, N);
        }
        samples.sort_unstable();
        let slow = jit.stats().slow_steps - before.slow_steps;
        println!(
            "{policy:?} N={} slow={slow} TSC_CPI={:.3}",
            N * 5,
            samples[2] as f64 / N as f64
        );
        assert_eq!(
            slow, 0,
            "baseline 02b9f9c3 had one slow step per guest instruction"
        );
        assert_eq!(vm.run(N * 5).unwrap().retired, N * 5);
        assert_eq!(vm.state(), jit.state());
        assert_eq!(vm.state().pc, 8);
        assert!(vm.platform().ram == jit.platform().to_bytes());
    }
}

use crate::common::{ENTRY_PA, RESULT_PA, build_machine, read_u64, write_words};
use fyrun_types::HostSimdCap;

fn differential(
    words: &[u32],
    state: CpuState,
    p: PauthPolicy,
    cap: HostSimdCap,
    cold: u64,
) -> CpuState {
    let mut bus = image(words);
    if state.sys.sctlr_el1 & 1 != 0 {
        // Identity map the first L2 block as normal RAM.
        bus.ram[8192..8200].copy_from_slice(&0x401u64.to_le_bytes());
    }
    let cfg = config(p);
    let mut jit = Tier1JitEngine::with_arena(cfg, LeaseBus::from_bus(&bus), 0, 65536).unwrap();
    let mut vm = Interpreter::new_with_pauth(cfg, TranslationMode::SoftTlb, bus, 0).unwrap();
    jit.set_host_simd_cap(cap);
    vm.replace_state(state.clone()).unwrap();
    jit.replace_state(state).unwrap();
    let n = words.len() as u64;
    assert_eq!(jit.run(n).unwrap(), vm.run(n).unwrap(), "{words:x?}");
    assert_eq!(jit.state(), vm.state(), "{words:x?}");
    assert!(vm.platform().ram == jit.platform().to_bytes(), "{words:x?}");
    assert_eq!(vm.platform().uart, jit.platform().uart);
    assert_eq!(jit.stats().slow_steps, cold, "{words:x?} {p:?}");
    vm.state().clone()
}

fn check(words: &[u32], s: CpuState, policy: PauthPolicy, cold: u64) -> CpuState {
    differential(words, s, policy, HostSimdCap::Auto, cold)
}

#[test]
fn authenticated_edges() {
    for p in POLICIES {
        for key in [0, 0x400] {
            for (sign, branch, target) in [
                (0xdac103fe, 0xd65f0bff, 30),
                (0xdac103fe, 0xd71f0bdf, 30),
                (0xdac103fe, 0xd73f0bdf, 30),
                (0xdac123fe, 0xd61f0bdf, 30),
                (0xdac123fe, 0xd63f0bdf, 30),
                (0xdac103c1, 0xd73f083e, 1),
            ] {
                for tcr in [0, 1 << 37, (1 << 37) | (1 << 51)] {
                    let mut s = cpu();
                    s.sys.tcr_el1 = tcr;
                    s.x[target] = 0x100;
                    let valid = check(&[0xf100043f, sign | key, branch | key], s.clone(), p, 0);
                    assert_eq!(valid.pc, 0x100);
                    let mut bad = check(&[sign | key], s, p, 0);
                    bad.pc = 0;
                    bad.x[target] ^= 1 << 50;
                    assert_ne!(check(&[branch | key], bad.clone(), p, 0).pc, 0x100);
                    assert_eq!(check(&[branch | key, 0], bad, p, 1).sys.esr_el1 >> 26, 0x21);
                }
            }
        }
        let mut s = cpu();
        s.pstate.el = 0;
        s.pstate.spsel = false;
        s.sp_el0 = 0x1234;
        s.x[30] = 0xffff_8000_1234_5000;
        s.sys.tcr_el1 = (1 << 38) | (16 << 16);
        check(&[0xdac103fe, 0x9adf33e0, 0xd65f0bff], s.clone(), p, 0);
        s.sys.sctlr_el1 = 0;
        check(&[0x9adf3042, 0x9ac233e0, 0x9adf303f, 0xd73f083e], s, p, 0);
    }
}

#[test]
fn authenticated_loads() {
    for p in POLICIES {
        for b in 0..2 {
            let mut s = cpu();
            s.x[1] += 8;
            s.sys.tcr_el1 = 1 << 37;
            let sign = 0xdac12be1 | b << 10;
            let load = 0xf87ff420 | b << 23;
            for wb in [0, 0x800] {
                // First LDRA fills from the authenticated address. Second must hit.
                let r = check(&[sign, load, load | wb], s.clone(), p, 1);
                if wb != 0 {
                    assert_eq!(r.x[1], 4096);
                }
                let mut bad = check(&[sign], s.clone(), p, 0);
                bad.pc = 0;
                bad.x[1] ^= 1 << 50;
                let fault = check(&[load | wb], bad.clone(), p, 1);
                assert_eq!((fault.x[1], fault.sys.esr_el1 >> 26), (bad.x[1], 0x25));
            }
            check(&[0xf81f8022, sign, load | 0x801], s, p, 1);
            let mut sp = cpu();
            sp.sys.sctlr_el1 = 8;
            check(&[0xf9400023, 0xf8201fe0 | b << 23], sp.clone(), p, 1);
            sp.sp_el1 += 8;
            assert_eq!(
                check(&[0xf8201fe0 | b << 23], sp, p, 1).sys.esr_el1 >> 26,
                0x26
            );
        }
    }
}

fn ordered(size: u32) -> Vec<u32> {
    let mut words = vec![0x089ffc22, 0x08dffc23, 0x38bfc024, 0x191f8022, 0x195f8025];
    if size < 3 {
        words.push(0x199f8026);
    }
    if size < 2 {
        words.push(0x19df8027);
    }
    words.iter().map(|w| w | size << 30).collect()
}

#[test]
fn ordered_up_smp_and_fallbacks() {
    let machine = build_machine(4, 4);
    for size in 0u32..4 {
        let mut words = vec![0xf940003f]; // warm the same mapping before STLR
        words.extend(ordered(size));
        let mut s = cpu();
        s.x[1] += 16;
        let reference = check(&words, s.clone(), NullCompat, 1);
        s.pc = ENTRY_PA;
        s.x[1] = RESULT_PA + 16;
        write_words(machine.memory(), ENTRY_PA, &words);
        let mut jit = Tier1JitEngine::with_arena(
            config(NullCompat),
            machine.vcpu_platform(0).unwrap(),
            0,
            65536,
        )
        .unwrap();
        jit.replace_state(s).unwrap();
        jit.run(words.len() as u64).unwrap();
        assert_eq!(&jit.state().x[2..], &reference.x[2..]);
        assert_eq!(jit.stats().slow_steps, 1);
        if size != 0 {
            for word in words.into_iter().skip(1) {
                let mut s = cpu();
                s.x[1] += 17;
                assert_eq!(check(&[word], s, NullCompat, 1).sys.esr_el1 & 63, 0x21);
            }
        }
    }
    let mut s = cpu();
    s.x[1] = 0x0900_0000;
    check(&[0x889ffc22, 0x99000022, 0x88dffc23], s, NullCompat, 3);
}

#[test]
fn extended_atomic_boundaries() {
    for size in 0u32..4 {
        let sign = 1u64 << ((8 << size) - 1);
        for op in 1..=7 {
            for order in 0..4 {
                for rt in [0, 31] {
                    let word = 0x38220020 | size << 30 | order << 22 | op << 12 | rt;
                    for (old, value) in [(sign, u64::MAX), (sign - 1, sign), (u64::MAX, 0)] {
                        let mut s = cpu();
                        s.x[2] = value;
                        s.x[3] = old;
                        check(&[0xf9000023, word], s, NullCompat, 1);
                    }
                }
            }
        }
    }
    let mut s = cpu();
    s.x[1] += 63;
    check(&[0xf8222023], s, NullCompat, 1);
    // The conflicting RMW invalidates the reservation and replaces the exclusive fill.
    let r = check(&[0xc85f7c20, 0xf8224023, 0xc8047c22], cpu(), NullCompat, 3);
    assert_eq!(r.x[4], 1);
}

fn contention(native: bool) -> [u64; 7] {
    let m = build_machine(4, 4);
    let mut words = Vec::new();
    for op in 1..=7 {
        words.push(0xf8e2001f | op << 12 | (op + 3) << 5);
    }
    words.push(0x17ff_fff9);
    write_words(m.memory(), ENTRY_PA, &words);
    for i in [0, 3, 6] {
        write_words(m.memory(), RESULT_PA + i * 64, &[u32::MAX; 2]);
    }
    let barrier = std::sync::Barrier::new(4);
    std::thread::scope(|scope| {
        for id in 0..4 {
            let p = m.vcpu_platform(id).unwrap();
            let barrier = &barrier;
            scope.spawn(move || {
                let mut s = cpu();
                s.pc = ENTRY_PA;
                s.x[2] = 1 << id;
                for i in 0..7 {
                    s.x[4 + i] = RESULT_PA + 64 * i as u64;
                }
                let n = 8 * 1025;
                let cfg = config(NullCompat);
                if native {
                    let mut jit = Tier1JitEngine::with_arena(cfg, p, id, 65536).unwrap();
                    jit.replace_state(s).unwrap();
                    barrier.wait();
                    assert_eq!(jit.run(n).unwrap().retired, n);
                    assert!(jit.stats().fast_hits > 0);
                } else {
                    let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, p, id).unwrap();
                    vm.replace_state(s).unwrap();
                    barrier.wait();
                    assert_eq!(vm.run(n).unwrap().retired, n);
                }
            });
        }
    });
    std::array::from_fn(|i| read_u64(m.memory(), RESULT_PA + i as u64 * 64))
}

#[test]
fn four_cpu_contention() {
    let reference = contention(false);
    assert_eq!(reference, [!15, 15, 15, 8, 0, 8, 1]);
    assert_eq!(contention(true), reference);
}

fn vectors() -> CpuState {
    let mut s = cpu();
    s.v[0] = 0x1020304050607080_8182838485868788;
    s.v[1] = 0xff0088fe11223344_abcdef778899aabb;
    s.v[2] = 0x8081828384858687_fedcba9876543210;
    s
}

#[test]
fn vector_widths_aliases_and_guards() {
    for q in [0, 1 << 30] {
        let mut ops = vec![0x0ee21c20, 0x2e621c20, 0x2ea21c20, 0x2ee21c20, 0x2e205820];
        for size in 0u32..4 {
            let mut add = |word: u32| ops.push(word | size << 22);
            if size < 3 || q != 0 {
                for base in [0x0e021820, 0x0e022820, 0x0e023820] {
                    add(base);
                    add(base | 0x4000);
                }
            }
            if size < 3 {
                for op in [0x0e229420, 0x2e229420, 0x0e212820, 0x0e200820] {
                    add(op);
                }
                if size < 2 || q != 0 {
                    add(0x0e31b820);
                }
            }
            if size < 2 {
                add(0x2e200820);
            }
            if size == 0 {
                add(0x0e201820);
            }
        }
        for w in ops {
            for cap in [HostSimdCap::Auto, HostSimdCap::Sse2] {
                for rd in 0..3 {
                    differential(&[w | q | rd], vectors(), NullCompat, cap, 0);
                }
            }
            let mut s = vectors();
            s.sys.cpacr_el1 = 0;
            assert_eq!(check(&[w | q], s, NullCompat, 1).sys.esr_el1 >> 26, 7);
        }
    }
    // Force XMM eviction followed by in-place accumulation, native CNT, and a rare RBIT fallback.
    let mut ops: Vec<_> = (0..24).map(|rd| 0x6e205820 | rd).collect();
    ops.extend([0x4e229420, 0x4ea29421, 0x4e205820]);
    check(&ops, vectors(), NullCompat, 0);
    ops.push(0x6e605820); // RBIT v0.16b, v1.16b (unlowered VectorExt fallback)
    check(&ops, vectors(), NullCompat, 1);
}

#[test]
fn contiguous_structures() {
    for q in [0, 1 << 30] {
        for post in [0, 0x009f0000] {
            for size in 0u32..4 {
                let op = 0x0c007020 | q | post | size << 10;
                let mut s = vectors();
                s.x[3] = s.x[1];
                s.v[2] = u128::MAX;
                let r = check(&[0xf9400024, op, op | 0x400042], s, NullCompat, 1);
                let expected = if q == 0 {
                    r.v[0] & u128::from(u64::MAX)
                } else {
                    r.v[0]
                };
                assert_eq!(r.v[2], expected);
            }
        }
    }
    let mut s = vectors();
    s.x[1] += 3;
    check(&[0x4c007020, 0x4c407022], s.clone(), NullCompat, 1);
    let fault = check(&[0xf94003e5, 0x4cdf7c20], s.clone(), NullCompat, 2);
    assert_eq!(fault.sys.esr_el1 & 63, 0x21);
    s.sys.tcr_el1 = 39;
    s.sys.ttbr0_el1 = 8192;
    s.sys.mair_el1 = 255;
    s.sys.sctlr_el1 |= 1;
    check(&[0x4c007c20, 0x4c407c22], s.clone(), NullCompat, 1);
    s.sys.sctlr_el1 |= 2;
    let fault = check(&[0xf94003e5, 0x4cdf7c20], s.clone(), NullCompat, 2);
    assert_eq!((fault.sys.esr_el1 & 63, fault.x[1]), (0x21, s.x[1]));
    s.sys.sctlr_el1 &= !3;
    s.x[1] = 8184;
    check(&[0x4c007020, 0x4c407022], s.clone(), NullCompat, 2);
    s.sys.cpacr_el1 = 0;
    check(&[0x4cdf7020], s, NullCompat, 1);
    // Multi-register LD1 and interleaved LD2 now hit natively after the warming load.
    check(&[0xf9400024, 0x4c40a020], vectors(), NullCompat, 1);
    check(&[0xf9400024, 0x4c408020], vectors(), NullCompat, 1);
    check(&[0xf9400024, 0x4cc27020], vectors(), NullCompat, 2);
}

#[path = "arm64e_structures.rs"]
mod structures;
