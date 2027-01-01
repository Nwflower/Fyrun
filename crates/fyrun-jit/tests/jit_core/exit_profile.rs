#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]

use crate::common::{Bus, LeaseBus};
use fyrun_arm64::*;
use fyrun_jit::*;

fn engine(words: &[u32], cpu: CpuState) -> Tier1JitEngine<LeaseBus> {
    let mut bus = Bus::new(0x20_000);
    for (slot, w) in bus.ram.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        slot.copy_from_slice(&w.to_le_bytes());
    }
    let mut jit =
        Tier1JitEngine::with_arena(default_macos_config(), LeaseBus::from_bus(&bus), 0, 65536)
            .unwrap();
    jit.replace_state(cpu).unwrap();
    jit
}

// Keep this prefix independently buildable against the pre-C0 engine.
#[cfg(not(debug_assertions))]
#[test]
fn disabled_native_loop() {
    use std::time::Instant;
    const N: u64 = 32_000_000;
    let mut code = [0x9100_0400; 8]; // seven ADD X0, X0, #1
    code[7] = 0x17ff_fff9; // B -28
    let mut jit = engine(&code, CpuState::default());
    jit.run(N).unwrap();
    let mut samples = [0u128; 21];
    for ns in &mut samples {
        let start = Instant::now();
        let out = jit.run(N).unwrap();
        *ns = start.elapsed().as_nanos();
        assert_eq!(out.retired, N);
    }
    assert_eq!(jit.stats().slow_steps, 0);
    assert_eq!(jit.state().x[0], N / 8 * 7 * 22);
    samples.sort_unstable();
    let median = samples[samples.len() / 2];
    println!("disabled_native_loop retired/sample={N} median_ns={median}");
    if let Ok(value) = std::env::var("C0_BASELINE_NS") {
        let baseline = value.parse::<u128>().unwrap();
        assert!(median * 100 <= baseline * 101, "{median} vs {baseline}");
    }
}

// C0 profile tests
use ExitReasonBucket::*;

const UDIV: u32 = 0x9ac2_0820;
const CRC32X: u32 = 0x9ac2_4c26;
const LD1: u32 = 0x4c40_7020;
const LITERAL: u32 = 0x5800_0203; // LDR X3, PC+64
const MRS: u32 = 0xd53b_e044; // CNTVCT_EL0
const UNIMPL_OTHER: u32 = 0x04a0_0000; // unimplemented SVE
const LDR: u32 = 0xf940_0020;
const LDR_Q: u32 = 0x3dc0_0023;
const FADD: u32 = 0x1e22_2820;
const LDXR: u32 = 0xc85f_7c22;

fn state() -> CpuState {
    let mut cpu = CpuState::default();
    cpu.sys.cpacr_el1 = 3 << 20;
    cpu.x[1] = 0x2000;
    cpu.x[2] = 3;
    cpu.v[1] = 4f32.to_bits().into();
    cpu.v[2] = 3f32.to_bits().into();
    cpu
}

fn profiled(words: &[u32], cpu: CpuState) -> Tier1JitEngine<LeaseBus> {
    let mut jit = engine(words, cpu);
    jit.set_exit_profiling(true);
    jit
}

fn check(jit: &Tier1JitEngine<impl JitPlatform>, expected: &[(ExitReasonBucket, u64)]) {
    let p = jit.exit_profile();
    assert_eq!(jit.stats().slow_steps, p.total());
    assert_eq!(p.edge_counts.iter().sum::<u64>(), p.total());
    assert_eq!(
        p.atomic_edge_counts.iter().sum::<u64>(),
        p.count(AtomicOrExclusiveFallback)
    );
    assert_eq!(
        p.atomic_mode_counts.iter().sum::<u64>(),
        p.count(AtomicOrExclusiveFallback)
    );
    assert_eq!(
        p.dispatch_bail_counts.iter().sum::<u64>(),
        p.count(DispatchNoWordOrFault)
    );
    for b in ExitReasonBucket::ALL {
        let want = expected.iter().find(|x| x.0 == b).map_or(0, |x| x.1);
        assert_eq!(p.count(b), want, "{}", b.name());
    }
}

#[test]
fn aese_only_exits_when_fpen_traps() {
    const AESE: u32 = 0x4e28_4820;
    let mut cpu = state();
    cpu.fpcr = 1 << 22;
    let mut enabled = profiled(&[AESE], cpu.clone());
    assert_eq!(enabled.run(1).unwrap().retired, 1);
    assert_eq!(enabled.stats().native_retired, 1);
    check(&enabled, &[]);

    cpu.sys.cpacr_el1 = 0;
    let mut disabled = profiled(&[AESE], cpu);
    assert_eq!(disabled.run(1).unwrap().retired, 0);
    check(&disabled, &[(FpFpenOrFpcrBail, 1)]);
}

#[test]
fn every_bucket_and_fault_precedence() {
    for (word, bucket) in [
        (CRC32X, UnsupportedIntExt),
        (LD1, UnsupportedMemExt),
        (LITERAL, MemFastMissScalar),
        (UNIMPL_OTHER, UnsupportedOtherOpcode),
        (0x1e64_4020, UnsupportedOtherOpcode), // FRINTN, no native lowering
        (LDR, MemFastMissScalar),
        (LDR_Q, MemFastMissVector),
        (FADD, FpFpenOrFpcrBail),
        (MRS, SysregOrBarrier),
        (0xd538_1000, SysregOrBarrier), // MRS X0, SCTLR_EL1
        (LDXR, AtomicOrExclusiveFallback),
        (0x4820_7c82, AtomicOrExclusiveFallback), // CASP
        (0xf822_0023, AtomicOrExclusiveFallback), // cold LDADD
        (0, DispatchNoWordOrFault),
    ] {
        let mut cpu = state();
        cpu.fpcr = 1 << 22;
        let mut jit = profiled(&[word], cpu);
        jit.run(1).unwrap();
        check(&jit, &[(bucket, 1)]);
        if bucket == UnsupportedOtherOpcode {
            assert_eq!(jit.exit_profile().top_other_opcodes(), [(word, 1)]);
        }
    }

    for pc in [2, 0x20_000] {
        let mut jit = profiled(&[UDIV], CpuState { pc, ..state() });
        assert_eq!(jit.run(1).unwrap().retired, 0);
        check(&jit, &[(DispatchNoWordOrFault, 1)]);
        assert_eq!(
            jit.exit_profile().edge_counts[ExitEdge::DispatchBail as usize],
            1
        );
        assert_eq!(
            jit.exit_profile().dispatch_bail_counts[DispatchBailReason::FetchOrWindow as usize],
            1
        );
        assert_eq!(
            jit.exit_profile().per_million(DispatchNoWordOrFault, 0),
            None
        );
    }
    for word in [LDR_Q, FADD, 0x4e22_8423] {
        let mut cpu = state();
        cpu.sys.cpacr_el1 = 0;
        let mut jit = profiled(&[word], cpu);
        assert_eq!(jit.run(1).unwrap().retired, 0);
        check(&jit, &[(FpFpenOrFpcrBail, 1)]);
        assert_eq!(jit.stats().fast_misses, 0);
    }
}

#[test]
fn vector_refill_and_store_reservation() {
    for enabled in [false, true] {
        let mut jit = engine(&[LDR_Q, 0x3d80_0023], state());
        jit.set_exit_profiling(enabled);
        assert_eq!(jit.run(2).unwrap().retired, 2);
        assert_eq!((jit.stats().fast_hits, jit.stats().fast_misses), (1, 1));
        if enabled {
            check(&jit, &[(MemFastMissVector, 1)]);
        } else {
            assert_eq!(jit.exit_profile().total(), 0);
        }
    }
    // The warmed STR passes address guards but must invalidate LDXR's reservation.
    let mut jit = profiled(&[LDR, LDXR, 0xf900_0023, 0xc805_7c24], state());
    assert_eq!(jit.run(4).unwrap().retired, 4);
    assert_eq!(jit.state().x[5], 1);
    check(
        &jit,
        &[(MemFastMissScalar, 1), (AtomicOrExclusiveFallback, 3)],
    );
}

#[test]
fn smp_pair_checks_translation_before_line_boundary() {
    use crate::common::{DATA_PA, ENTRY_PA, TEST_RAM_MIB, build_machine, write_words};
    let machine = build_machine(TEST_RAM_MIB, 2);
    // Warm the page, then STP and STNP at +0, +56 (cross-line) and +4088 (cross-page).
    write_words(
        machine.memory(),
        ENTRY_PA,
        &[
            LDR,
            0xa900_0c22,
            0xa903_8c22,
            0xa900_0c82,
            LDR,
            0xa800_0c22,
            0xa803_8c22,
            0xa800_0c82,
        ],
    );
    let mut cpu = machine.initial_cpu_state();
    cpu.x[1] = DATA_PA;
    cpu.x[4] = DATA_PA + 4088;
    // Hold an unrelated vCPU 1 reservation so guarded SMP store stripe checks are active.
    machine
        .monitor()
        .record_with::<fyrun_types::VmmError>(1, DATA_PA + 0x4000, 8, || Ok(0))
        .unwrap()
        .unwrap();
    let platform = machine.vcpu_platform(0).unwrap();
    let mut jit = Tier1JitEngine::with_arena(default_macos_config(), platform, 0, 65536).unwrap();
    jit.replace_state(cpu).unwrap();
    jit.set_exit_profiling(true);
    for pair in 0..2 {
        assert_eq!(jit.run(2).unwrap().retired, 2);
        assert_eq!(jit.stats().fast_hits, pair + 1);
        check(
            &jit,
            &[
                (MemFastMissScalar, 2 * pair + 1),
                (AtomicOrExclusiveFallback, pair),
            ],
        );
        for misses in [1, 2] {
            assert_eq!(jit.run(1).unwrap().retired, 1);
            check(
                &jit,
                &[
                    (MemFastMissScalar, 2 * pair + misses),
                    (AtomicOrExclusiveFallback, pair + 1),
                ],
            );
        }
        assert_eq!(
            jit.exit_profile().edge_counts[ExitEdge::TlbSpanEnd as usize],
            pair + 1
        );
    }
}

#[test]
fn default_off_pause_resume_and_reset() {
    let mut jit = engine(&[CRC32X, MRS, CRC32X, UNIMPL_OTHER], state());
    jit.run(1).unwrap();
    assert_eq!(jit.stats().slow_steps, 1);
    assert_eq!(jit.exit_profile(), ExitProfile::default());
    jit.set_exit_profiling(true);
    jit.run(1).unwrap();
    jit.set_exit_profiling(false);
    jit.run(1).unwrap();
    assert_eq!(jit.exit_profile().total(), 1);
    assert_eq!(jit.exit_profile().count(SysregOrBarrier), 1);
    jit.set_exit_profiling(true);
    jit.run(1).unwrap();
    assert_eq!(jit.exit_profile().total(), 2);
    assert_eq!(jit.exit_profile().top_other_opcodes(), [(UNIMPL_OTHER, 1)]);
    jit.reset_exit_profile();
    assert_eq!(jit.exit_profile(), ExitProfile::default());
    let base = jit.stats().slow_steps;
    assert_eq!(base, 4);
    jit.run(1).unwrap();
    assert_eq!(jit.stats().slow_steps - base, jit.exit_profile().total());
    assert_eq!(jit.exit_profile().total(), 1);
}

#[test]
fn bounded_table_admits_late_hot_words() {
    let mut jit = profiled(&[UNIMPL_OTHER], state());
    for i in 0..24u32 {
        let word = 0x0400_0000 | i; // unimplemented SVE
        jit.platform_mut()
            .write(fyrun_types::Gpa(0), &word.to_le_bytes())
            .unwrap();
        assert_eq!(jit.run(1).unwrap().reason, ExitReason::Unimplemented(word));
    }
    jit.platform_mut()
        .write(fyrun_types::Gpa(0), &UNIMPL_OTHER.to_le_bytes())
        .unwrap();
    for _ in 0..20 {
        assert_eq!(
            jit.run(1).unwrap().reason,
            ExitReason::Unimplemented(UNIMPL_OTHER)
        );
    }
    check(&jit, &[(UnsupportedOtherOpcode, 44)]);
    let p = jit.exit_profile();
    assert!(p.other_opcodes_truncated());
    assert_eq!(p.top_other_opcodes().len(), 16);
    assert_eq!(p.top_other_opcodes()[0], (UNIMPL_OTHER, 20));
}

fn report(name: &str, jit: &Tier1JitEngine<LeaseBus>, retired: u64) {
    let p = jit.exit_profile();
    let rates: Vec<_> = ExitReasonBucket::ALL
        .into_iter()
        .filter(|&b| p.count(b) != 0)
        .map(|b| format!("{}={:.3}", b.name(), p.per_million(b, retired).unwrap()))
        .collect();
    println!(
        "{name:<13} retired={retired} slow={} per_million={:.3} [{}] other={:x?}",
        p.total(),
        p.total() as f64 * 1e6 / retired as f64,
        rates.join(", "),
        p.top_other_opcodes()
    );
}

#[test]
fn exit_profile_counts_slow_paths_and_unsupported_instructions() {
    const N: u64 = 1024;
    let mut cpu = state();
    cpu.x[5] = N;
    let boot = [
        LITERAL,
        UDIV,
        CRC32X,
        MRS,
        0xf100_04a5, // SUBS X5,X5,#1
        0x54ff_ff61, // B.NE -20
        UNIMPL_OTHER,
    ];
    let mut jit = profiled(&boot, cpu);
    let out = jit.run(N * 6 + 1).unwrap();
    assert_eq!(out.reason, ExitReason::Unimplemented(UNIMPL_OTHER));
    assert_eq!(out.retired, N * 6);
    assert_eq!(jit.platform().clocks, N);
    check(
        &jit,
        &[
            (UnsupportedIntExt, N),
            (MemFastMissScalar, 1),
            (SysregOrBarrier, N),
            (UnsupportedOtherOpcode, 1),
        ],
    );
    assert_eq!(jit.exit_profile().top_other_opcodes(), [(UNIMPL_OTHER, 1)]);
    report("linux-probe", &jit, out.retired);

    let int = [
        UDIV,
        0x9ac2_0c23,
        0x9ac2_2024,
        0xdac0_1025,
        0x93c2_1c26,
        0x17ff_fffb,
    ]; // SDIV, LSLV, CLZ, EXTR, B -20
    let mut jit = profiled(&int, state());
    let out = jit.run(N * 6).unwrap();
    assert_eq!(out.retired, N * 6);
    check(&jit, &[]);
    report("integer-ext", &jit, out.retired);

    let mem = [
        0xa9bf_7bfd,
        LDR,
        0x3dc0_0044, // STP pre, LDR X0, LDR Q4
        0x9102_0021,
        0x9102_0042, // two independent 128-byte strides
        0xa8c1_7bfd,
        0x17ff_fffa, // LDP post, B -24
    ];
    let mut cpu = state();
    cpu.sp_el1 = 0x1f000;
    cpu.x[2] = 0x10_000;
    let mut jit = profiled(&mem, cpu);
    let out = jit.run(384 * 7).unwrap();
    assert_eq!(out.retired, 384 * 7);
    assert_eq!(jit.state().sp(), 0x1f000);
    assert_eq!(jit.stats().fast_hits, 384 * 4 - 25);
    assert_eq!(jit.stats().fast_misses, 25);
    check(&jit, &[(MemFastMissScalar, 13), (MemFastMissVector, 12)]);
    report("stride-stack", &jit, out.retired);

    let fp = [FADD, 0x4e22_8423, 0x17ff_fffe]; // ADD V3.16B,V1.16B,V2.16B, B -8
    for (name, bits, fpcr, bails) in [
        ("fp-neon", 4f32.to_bits(), 0, 0),
        ("fp-nan", 0x7fc1_2345, 0, N),
        ("fp-fpcr", 4f32.to_bits(), 1 << 22, N),
    ] {
        let mut cpu = state();
        cpu.v[1] = bits.into();
        cpu.fpcr = fpcr;
        let mut jit = profiled(&fp, cpu);
        let out = jit.run(N * 3).unwrap();
        assert_eq!(out.retired, N * 3);
        assert_eq!(jit.stats().native_retired, out.retired - bails);
        check(&jit, &[(FpFpenOrFpcrBail, bails)]);
        report(name, &jit, out.retired);
    }
}
