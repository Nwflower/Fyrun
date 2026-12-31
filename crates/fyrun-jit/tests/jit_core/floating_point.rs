#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]

use crate::common::{Bus, LeaseBus};
use fyrun_arm64::*;
use fyrun_jit::*;
use fyrun_types::HostSimdCap;
use std::time::Instant;

fn state() -> CpuState {
    let mut cpu = CpuState::default();
    cpu.sys.cpacr_el1 = 3 << 20;
    cpu.v[0] = u128::MAX;
    cpu.v[1] = 4f64.to_bits().into();
    cpu.v[2] = 3f64.to_bits().into();
    cpu.v[3] = 5f64.to_bits().into();
    cpu.fpsr = 1 << 27;
    cpu
}

fn engines(words: &[u32], cpu: CpuState) -> (Interpreter<LeaseBus>, Tier1JitEngine<LeaseBus>) {
    let mut bus = Bus::new(4096);
    for (slot, w) in bus.ram.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        slot.copy_from_slice(&w.to_le_bytes());
    }
    let cfg = default_macos_config();
    let mut jit = Tier1JitEngine::with_arena(cfg, LeaseBus::from_bus(&bus), 0, 65536).unwrap();
    let mut vm =
        Interpreter::new_with_pauth(cfg, TranslationMode::SoftTlb, LeaseBus::from_bus(&bus), 0)
            .unwrap();
    vm.replace_state(cpu.clone()).unwrap();
    jit.replace_state(cpu).unwrap();
    (vm, jit)
}

fn diff(words: &[u32], cpu: CpuState) -> (CpuState, JitStats) {
    let (mut vm, mut jit) = engines(words, cpu);
    let n = words.len() as u64;
    assert_eq!(vm.run(n).unwrap(), jit.run(n).unwrap(), "{words:x?}");
    assert_eq!(vm.state(), jit.state(), "{words:x?}");
    assert_eq!(vm.platform().to_bytes(), jit.platform().to_bytes());
    (jit.state().clone(), jit.stats())
}

fn native(words: &[u32], cpu: CpuState) -> CpuState {
    let (s, stats) = diff(words, cpu);
    assert_eq!(stats.native_retired, words.len() as u64, "{words:x?}");
    assert_eq!(stats.slow_steps, 0);
    s
}

#[test]
fn scalar_moves_arithmetic_predicates_and_aliases() {
    for double in [0, 1 << 22] {
        let mut s = state();
        if double == 0 {
            s.v[1] = 4f32.to_bits().into();
            s.v[2] = 3f32.to_bits().into();
        }
        s.v[1] |= u128::MAX << 64;
        for op in [
            0x1e222820, 0x1e223820, 0x1e220820, 0x1e221820, 0x1e21c020, 0x1e204020, 0x1e20c020,
            0x1e214020, 0x1e224820, 0x1e225820, 0x1e226820, 0x1e227820, 0x1e222020, 0x1e202038,
        ] {
            native(&[op | double], s.clone());
        }
        for cond in 0..16 {
            native(
                &[0x1e222020 | double, 0x1e220c20 | double | (cond << 12)],
                s.clone(),
            );
        }
        for imm in 0..256 {
            native(&[0x1e201000 | (imm << 13) | double], s.clone());
        }
    }
    native(
        &[
            0x1e2e1000, 0x1e22c001, 0x1e624022, 0x1e260043, 0x1e270064, 0x9e660025, 0x9e6700a6,
            0x9e6703ff, 0x9e6603ff,
        ],
        state(),
    );
    native(&[0xf100003f, 0x1e620c22, 0x1e622020, 0x9a820023], state());
}

fn packed(bits: u32, value: f64) -> u128 {
    let v = if bits == 32 {
        u128::from((value as f32).to_bits())
    } else {
        u128::from(value.to_bits())
    };
    (0..128 / bits).fold(0, |n, i| n | (v << (bits * i)))
}

#[test]
fn vector_and_fma_policy() {
    let fma = is_x86_feature_detected!("avx") && is_x86_feature_detected!("fma");
    println!(
        "host avx2={} fma={fma} f16c={}",
        is_x86_feature_detected!("avx2"),
        is_x86_feature_detected!("f16c")
    );
    for (shape, bits) in [(0, 32), (0x40000000, 32), (0x40400000, 64)] {
        let mut s = state();
        s.v[0] = packed(bits, 1.);
        s.v[1] = packed(bits, 4.);
        s.v[2] = packed(bits, 3.);
        if shape == 0 {
            s.v[1] |= u128::MAX << 64;
            s.v[2] &= u128::from(u64::MAX);
        }
        for op in [
            0x0e22d420, 0x0ea2d420, 0x2e22dc20, 0x2e22fc20, 0x0ea0f820, 0x2ea0f820, 0x2ea1f820,
            0x0e22f420, 0x0ea2f420, 0x0e22e420, 0x2ea2e420, 0x2e22e420,
        ] {
            native(&[shape | op], s.clone());
        }
        for op in [0x0e22cc20, 0x0ea2cc20] {
            assert_eq!(
                diff(&[shape | op], s.clone()).1.native_retired,
                u64::from(fma)
            );
        }
        for u in [0, 1 << 29] {
            native(&[shape | u | 0x0ea1b820, shape | u | 0x0e21d800], s.clone());
        }
    }
    for variant in [0, 0x8000, 0x200000, 0x208000] {
        let mut s = state();
        s.v[1] = (1. + f64::EPSILON).to_bits().into();
        s.v[2] = (1. - f64::EPSILON).to_bits().into();
        s.v[3] = (-1f64).to_bits().into();
        assert_eq!(
            diff(&[0x1f420c20 | variant], s).1.native_retired,
            u64::from(fma)
        );
    }
    let (mut vm, mut jit) = engines(&[0x1f420c20, 0x17ffffff], state());
    for cap in [HostSimdCap::Auto, HostSimdCap::Sse2, HostSimdCap::Avx2] {
        jit.set_host_simd_cap(cap);
        let before = jit.stats().native_retired;
        assert_eq!(vm.run(2).unwrap(), jit.run(2).unwrap());
        assert_eq!(vm.state(), jit.state());
        assert_eq!(
            jit.stats().native_retired - before,
            1 + u64::from(fma && cap != HostSimdCap::Sse2)
        );
    }
}

#[test]
fn nan_zeros_flags_and_control_fallback() {
    for (op, a, b, flags) in [
        (0x1e222820, 0x7fc12345, 0x7f800001, 1),
        (0x1e223820, 0xffc12345, 0, 0),
        (0x1e221820, 0x3f800000, 0x80000000, 2),
        (0x1e221820, 0, 0, 1),
        (0x1e220820, 0x7f7fffff, 0x40000000, 20),
        (0x1e220820, 1, 0x3f000000, 24),
        (0x1e220820, 0x00800000, 0x3f7fffff, 24),
        (0x1e21c020, 0xbf800000, 0, 1),
        (0x1e225820, 0, 0x80000000, 0),
        (0x1e224820, 0x80000000, 0, 0),
        (0x1e226820, 0xffc12345, 1, 0),
        (0x1e227820, 1, 0xffc12345, 0),
    ] {
        let mut s = state();
        s.v[1] = a;
        s.v[2] = b;
        let (r, stats) = diff(&[op], s);
        assert_eq!(stats.slow_steps, 1, "{op:x}");
        assert_eq!(r.fpsr, (1 << 27) | flags);
    }
    for op in [0x1e622020, 0x1e622030, 0x1e602028, 0x1e602038] {
        let mut s = state();
        s.v[1] = f64::NAN.to_bits().into();
        let (r, stats) = diff(&[op], s);
        assert_eq!(stats.slow_steps, 1);
        assert_eq!((r.pstate.nzcv, r.fpsr & 1), (3, (op >> 4) & 1));
    }
    for bit in [8, 9, 10, 11, 12, 15, 19, 22, 23, 24, 25, 26] {
        let mut s = state();
        s.fpcr = 1 << bit;
        s.v[1] = 1;
        s.v[2] = 0xffc12345;
        assert_eq!(diff(&[0x1e222820], s).1.slow_steps, 1);
    }
    let mut s = state();
    s.v[1] = 0x3f800000_3f800000_00000000_7f7fffff;
    s.v[2] = 0x40400000_00000000_00000000_00800000;
    assert_eq!(diff(&[0x6e22fc20], s).0.fpsr, (1 << 27) | 0x17);
    for op in [0x1ee24020, 0x1e23c020] {
        assert_eq!(diff(&[op], state()).1.native_retired, 0);
    }
}

#[test]
fn integer_ranges_and_fractional_conversions() {
    for sf in [0, 1 << 31] {
        for double in [0, 1 << 22] {
            for u in [0, 1 << 16] {
                let from = 0x1e220020 | u | double | sf;
                let to = 0x1e380020 | u | double | sf;
                for n in [0, 1, 0xffff_ffff, 1 << 63, u64::MAX, (1 << 54) + 3] {
                    let mut s = state();
                    s.x[1] = n;
                    let (_, stats) = diff(&[from], s);
                    assert_eq!(
                        stats.native_retired,
                        u64::from(sf == 0 || u == 0 || n >> 63 == 0)
                    );
                }
                for n in [
                    2.75,
                    -0.5,
                    -12.,
                    2f64.powi(31),
                    2f64.powi(32),
                    2f64.powi(63),
                    2f64.powi(64),
                    f64::INFINITY,
                    f64::NEG_INFINITY,
                    f64::NAN,
                ] {
                    let mut s = state();
                    s.v[1] = packed(if double == 0 { 32 } else { 64 }, n);
                    let (_, stats) = diff(&[to], s);
                    if n == 2.75 {
                        assert_eq!(stats.native_retired, 1);
                    }
                }
            }
        }
    }
}

#[test]
fn dirty_evictions_helper_and_precise_exits() {
    let mut s = state();
    s.v[1] = packed(32, 2.);
    s.v[2] = packed(32, 3.);
    let words = [
        0x4e22d420, 0x4e22d403, 0x4e22d464, 0x4e22d485, 0x4e22d4a6, 0x4e22d4c7, 0x6e271ce7,
        0x4e220c08, 0x4ea20c09, 0x4e229c0a, 0x4ea29c0b, 0x4e012002, 0x4e22d40c, 0x6e27fd8c,
    ];
    for len in 1..words.len() {
        native(&words[..len], s.clone());
    }
    let (out, stats) = diff(&words, s.clone());
    assert_eq!(stats.native_retired, words.len() as u64 - 1);
    assert_eq!(stats.slow_steps, 1);
    assert_ne!(out.fpsr & 3, 0);
    // Keep the sentinel probe entirely in generated code. SysV allows
    // the Rust TBL helper to clobber XMM6..15, unlike Win64.
    let mut probe = words;
    probe[11] = 0xd503201f;
    let (mut vm, mut jit) = engines(&probe, s.clone());
    let (count, preserved) = jit.run_one_block_checking_xmm(probe.len() as u64).unwrap();
    assert!(preserved);
    assert_eq!(count, stats.native_retired);
    vm.run(count).unwrap();
    assert_eq!(vm.state(), jit.state());
    s.sys.cpacr_el1 = 0;
    let (out, stats) = diff(&[0x91000400, 0x1e222820], s);
    assert_eq!(
        (stats.native_retired, out.sys.elr_el1, out.sys.esr_el1 >> 26),
        (1, 4, 7)
    );
}

#[test]
fn dirty_memory_fault_control_guard_and_sse2_ceiling() {
    let mut s = state();
    s.x[1] = 0x800;
    let store_reload = [
        0x1e622820, // FADD D0,D1,D2
        0x3d800020, // STR Q0,[X1]
        0x3dc00023, // LDR Q3,[X1]
        0x1e621864, // FDIV D4,D3,D2
    ];
    let (out, _) = diff(&store_reload, s.clone());
    assert_eq!(out.v[3], u128::from(7f64.to_bits()));
    s.x[1] = 0x4000;
    let (out, stats) = diff(&store_reload[..2], s.clone());
    assert_eq!((stats.native_retired, out.sys.elr_el1), (1, 4));
    assert_eq!(out.v[0], u128::from(7f64.to_bits()));

    s.fpcr = 1 << 22;
    let (_, stats) = diff(&[0x4ea18400, 0x1e622803], s.clone());
    assert_eq!((stats.native_retired, stats.slow_steps), (1, 1));
    s.fpcr = 0;
    let words = [
        0x1e622820, 0x1e621803, 0x1e620864, 0x1e624085, 0x1e622080, 0x1e625826,
    ];
    let (mut vm, mut jit) = engines(&words, s);
    jit.set_host_simd_cap(HostSimdCap::Sse2);
    let n = words.len() as u64;
    assert_eq!(vm.run(n).unwrap(), jit.run(n).unwrap());
    assert_eq!(vm.state(), jit.state());
    assert_eq!(jit.stats().native_retired, n);
}

#[test]
fn seeded_mixed_lanes() {
    let mut seed = 0x7a8123d4_503bb157u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        u128::from(seed)
    };
    for _ in 0..128 {
        let mut s = state();
        for v in &mut s.v {
            *v = (next() << 64) | next();
        }
        diff(
            &[
                0x4e22d424, 0x4ea2d425, 0x6e22dc26, 0x6e22fc27, 0x4e22cc28, 0x4e62cc29, 0x6ee1f82a,
                0x1e62402b, 0x1e22c02c, 0x6e21d82d, 0x6e61d82e, 0x6ea1b82f, 0x6ee1b830, 0x4e62f431,
                0x4ee2f432, 0x4e22e433, 0x6e62e434, 0x6ea2e435, 0x1f420c36,
            ],
            s,
        );
    }
}

#[test]
fn fp_neon_loop() {
    let mut s = state();
    s.v[1] = packed(32, 4.);
    s.v[2] = packed(32, 3.);
    let words = [
        0x4e22d420, 0x6e22dc03, 0x6e22fc64, 0x6ea1f885, 0x4ea0f8a6, 0x6ea0f8c7, 0x6e271ce8,
        0x17fffff9,
    ];
    let n = if cfg!(debug_assertions) {
        8_000
    } else {
        2_000_000
    };
    let (mut vm, mut jit) = engines(&words, s);
    let start = Instant::now();
    let a = vm.run(n).unwrap();
    let interp = start.elapsed();
    let start = Instant::now();
    let b = jit.run(n).unwrap();
    let native = start.elapsed();
    assert_eq!(a, b);
    assert_eq!(vm.state(), jit.state());
    assert_eq!(jit.stats().native_retired, n);
    assert_eq!(jit.stats().slow_steps, 0);
    println!(
        "fp_neon retired={n} interp={interp:?} jit={native:?} speedup={:.2}x",
        interp.as_secs_f64() / native.as_secs_f64()
    );
}
