#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]

use crate::common::{Bus, LeaseBus};
use fyrun_arm64::*;
use fyrun_jit::*;
use fyrun_types::{BusAccessResult, Gpa, HostSimdCap};

const DATA: u64 = 4096;
const END: u64 = DATA * 2;
const STNP: u32 = 0xa800_0c22; // X2,X3,[X1]
const LDNP: u32 = 0xa840_0c24; // X4,X3,[X1]
const LDRSB: u32 = 0x39c0_0026; // W6,[X1]
const LDRSH: u32 = 0x7980_0027; // X7,[X1]

struct Diff {
    jit: Tier1JitEngine<LeaseBus>,
    vm: Interpreter<LeaseBus>,
}

impl Diff {
    fn new(cap: HostSimdCap) -> Self {
        let bus = Bus::new(END as usize);
        let config = Arm64ExecConfig {
            tlb_entries_per_vcpu: 256,
            ..default_macos_config()
        };
        let mut jit =
            Tier1JitEngine::with_arena(config, LeaseBus::from_bus(&bus), 0, 65536).unwrap();
        jit.set_host_simd_cap(cap);
        jit.set_exit_profiling(true);
        let vm = Interpreter::new_with_pauth(
            config,
            TranslationMode::SoftTlb,
            LeaseBus::from_bus(&bus),
            0,
        )
        .unwrap();
        Self { jit, vm }
    }

    fn write(&mut self, addr: u64, bytes: &[u8]) {
        for bus in [self.jit.platform_mut(), self.vm.platform_mut()] {
            assert_eq!(
                bus.write(Gpa(addr), bytes).unwrap(),
                BusAccessResult::Handled
            );
        }
    }

    fn start(&mut self, cpu: CpuState, code: &[u32]) {
        let bytes: Vec<_> = code.iter().flat_map(|w| w.to_le_bytes()).collect();
        self.write(cpu.pc, &bytes);
        self.vm.replace_state(cpu.clone()).unwrap();
        self.jit.replace_state(cpu).unwrap();
    }

    fn check(&self, a: RunOutcome, b: RunOutcome) {
        assert_eq!(a, b);
        assert_eq!(self.vm.state(), self.jit.state());
        assert_eq!(
            self.vm.platform().to_bytes(),
            self.jit.platform().to_bytes()
        );
        assert_eq!(self.jit.stats().slow_steps, self.jit.exit_profile().total());
    }

    fn run(&mut self, steps: u64) -> RunOutcome {
        let a = self.vm.run(steps).unwrap();
        let b = self.jit.run(steps).unwrap();
        self.check(a, b);
        b
    }
}

fn random(seed: &mut u64) -> u64 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed
}

// Vary registers independently, including XZR, and force destination aliases.
fn integer(seed: &mut u64) -> u32 {
    let bits = random(seed) as u32;
    let sf = bits & 0x8000_0000;
    let rd = bits & 31;
    let rn = (bits >> 5) & 31;
    let rm = (bits >> 16) & 31;
    let ra = (bits >> 10) & 31;
    let dst = [rn, rm, ra, rd, rd, rd, rd, 31][(bits >> 21 & 7) as usize];
    let regs = rm << 16 | rn << 5 | dst;
    let kind = random(seed) % 24;
    let word = match kind {
        0..=1 => sf | 0x1ac0_0800 | (kind as u32) << 10 | regs,
        2..=5 => sf | 0x1ac0_2000 | (bits & 0xc00) | regs,
        6..=11 => {
            let op = if kind == 9 && sf == 0 {
                2
            } else {
                kind as u32 - 6
            };
            sf | 0x5ac0_0000 | op << 10 | rn << 5 | dst
        }
        12 => {
            let base = if sf != 0 { 0x93c0_0000 } else { 0x1380_0000 };
            base | (bits & if sf != 0 { 0xfc00 } else { 0x7c00 }) | regs
        }
        13..=16 => 0x1a00_0000 | (bits & 0xe000_0000) | regs,
        17..=20 => 0x3a40_0000 | (bits & 0xc01f_fbef),
        21..=22 => 0x9b20_0000 | (bits & 0x0080_fc00) | regs,
        _ => 0x9b40_7c00 | (bits & 0x0080_0000) | regs,
    };
    assert!(
        matches!(decode(word), Ok(Instruction::IntExt(_))),
        "{word:x}"
    );
    word
}

#[test]
fn crc32c_widths_aliases_flags_and_ieee_fallback() {
    for cap in [HostSimdCap::Sse2, HostSimdCap::Auto] {
        for base in [0x1ac0_5000, 0x1ac0_5400, 0x1ac0_5800, 0x9ac0_5c00] {
            for castagnoli in [true, false] {
                let mut diff = Diff::new(cap);
                let mut cpu = CpuState::default();
                cpu.pstate.nzcv = 9;
                cpu.x[0] = 0xdead_beef_0123_4567;
                cpu.x[9] = 0xfedc_ba98_7654_3210;
                cpu.x[1] = u64::MAX;
                cpu.x[2] = 0x8000_0001_80ff_aa55;
                let op = if castagnoli { base } else { base & !0x1000 };
                let words = [
                    op | (9 << 16), // Includes the observed CRC32CW 0x1ac95800.
                    op | (2 << 16) | (1 << 5) | 2,
                    op | (1 << 16) | (2 << 5) | 31,
                    op | (1 << 16) | (31 << 5) | 3,
                    op | (31 << 16) | (1 << 5) | 4,
                    op | (1 << 16) | (1 << 5) | 1,
                ];
                diff.start(cpu, &words);
                let count = words.len() as u64;
                assert_eq!(diff.run(count).retired, count);
                assert_eq!(diff.jit.state().pstate.nzcv, 9);
                let native =
                    castagnoli && cap == HostSimdCap::Auto && is_x86_feature_detected!("sse4.2");
                assert_eq!(diff.jit.stats().slow_steps, if native { 0 } else { count });
                assert_eq!(
                    diff.jit.stats().native_retired,
                    if native { count } else { 0 }
                );
            }
        }
        // Live flags from CMP must still feed ADC across the CRC.
        let mut diff = Diff::new(cap);
        diff.start(
            CpuState::default(),
            &[0xeb00_001f, 0x1ac9_5800, 0x9a1f_03e1],
        );
        diff.run(3);
        assert_eq!(diff.jit.state().x[1], 1);
    }
}

#[test]
fn randomized_differential() {
    const CASES: u64 = 100_000;
    for cap in [HostSimdCap::Sse2, HostSimdCap::Auto] {
        let mut diff = Diff::new(cap);
        let mut seed = 0x71d2_5289_9443_c001;
        for n in 0..CASES {
            let mut cpu = CpuState {
                x: std::array::from_fn(|_| random(&mut seed)),
                sp_el1: random(&mut seed),
                ..Default::default()
            };
            cpu.pstate.nzcv = random(&mut seed) as u8 & 15;
            let before = diff.jit.stats();
            if n % 10 == 0 {
                // First instruction populates the page. Only the second can hit.
                cpu.x[1] = DATA + (random(&mut seed) & 0xfc0);
                diff.write(cpu.x[1], &random(&mut seed).to_le_bytes());
                let ops = [
                    LDRSB,
                    LDRSH,
                    0x3980_0026,
                    0x79c0_0027,
                    0x38c0_0026,
                    0x7880_0027,
                    LDNP,
                    STNP,
                    0x2840_0c24,
                    0x2800_0c22,
                ];
                let op = ops[(n / 10 % 10) as usize];
                diff.start(cpu, &[op, op]);
                assert_eq!(diff.run(2).retired, 2);
                assert_eq!(diff.jit.stats().fast_hits - before.fast_hits, 1);
                assert_eq!(diff.jit.stats().fast_misses - before.fast_misses, 1);
            } else {
                let code: [u32; 4] = std::array::from_fn(|_| integer(&mut seed));
                let len = (n % 4 + 1) as usize;
                diff.start(cpu, &code[..len]);
                assert_eq!(diff.run(len as u64).retired, len as u64, "{code:x?}");
                assert_eq!(diff.jit.stats().slow_steps, before.slow_steps, "{code:x?}");
            }
        }
        println!(
            "cap={cap:?} host_bmi2={} host_lzcnt={} EXECUTED={CASES} discrepancies=0",
            is_x86_feature_detected!("bmi2"),
            is_x86_feature_detected!("lzcnt")
        );
    }
}

#[test]
fn division_counts_and_zero_shifts() {
    for cap in [HostSimdCap::Sse2, HostSimdCap::Auto] {
        let mut d = Diff::new(cap);
        for sf in [0, 1 << 31] {
            let extr = if sf == 0 { 0x1382_0023 } else { 0x93c2_0023 };
            for x in [0, 1, u64::MAX, 1 << 63, 0xa5a5_8888_8000_0000] {
                for y in [0, u64::MAX, 0x1234_ffff_ffff, 1 << 32, 32, 64] {
                    let mut cpu = CpuState::default();
                    cpu.x[1] = x;
                    cpu.x[2] = y;
                    let code = [
                        sf | 0x1ac2_0c20,
                        sf | 0x1ac2_0824,
                        extr,
                        sf | 0x5ac0_1025,
                        sf | 0x5ac0_1426,
                        sf | 0x1ac2_2027,
                        sf | 0x1ac2_2428,
                        sf | 0x1ac2_2829,
                        sf | 0x1ac2_2c2a,
                    ];
                    d.start(cpu, &code);
                    d.run(code.len() as u64);
                }
            }
        }
        assert_eq!(d.jit.stats().slow_steps, 0);
    }
}

#[test]
fn lazy_flags_and_carry_chains() {
    let mut d = Diff::new(HostSimdCap::Auto);
    for nzcv in 0..16 {
        for cond in 0..16 {
            for form in [0x3a42_0020, 0x7a42_0820, 0xba42_0820, 0xfa42_0020] {
                let mut cpu = CpuState::default();
                cpu.pstate.nzcv = nzcv;
                cpu.x[1] = u64::MAX;
                cpu.x[2] = 1;
                let cmp = form | cond << 12 | u32::from(15 - nzcv);
                d.start(cpu.clone(), &[cmp]);
                d.run(1);
                // Forward CF across both borrow directions, consume pending
                // flags in CCMP/CCMN and observe the resulting carry.
                d.start(
                    cpu.clone(),
                    &[0xab02_0020, 0xfa02_0023, 0xba02_0024, cmp, 0x9a02_0025],
                );
                d.run(5);
                let code = [
                    0xab02_0020, // ADDS X0,X1,X2
                    0x9a02_0023, // ADC X3,X1,X2
                    0xfa02_0024, // SBCS X4,X1,X2
                    cmp,
                    0xba02_0025, // ADCS X5,X1,X2
                    0xda02_0026, // SBC X6,X1,X2
                    0xeb01_005f, // CMP X2,X1
                ];
                d.start(cpu, &code);
                d.run(code.len() as u64);
            }
        }
    }
    assert_eq!(d.jit.stats().slow_steps, 0);
}

#[test]
fn literal_ignores_encoded_base_and_sp_alignment() {
    let mut d = Diff::new(HostSimdCap::Auto);
    d.write(128, &0xfedc_ba98_8123_4567u64.to_le_bytes());
    for pc in [4, 252] {
        for op in [0x1800_0003, 0x5800_0003, 0x9800_0003] {
            let mut cpu = CpuState {
                pc,
                sp_el1: 3,
                ..Default::default()
            };
            cpu.sys.sctlr_el1 = 8;
            let offset = ((128u32.wrapping_sub(pc as u32) >> 2) & 0x7ffff) << 5;
            let before = d.jit.stats();
            d.start(cpu, &[op | offset, 0x17ff_ffff]);
            assert_eq!(d.run(4).retired, 4);
            assert_eq!(d.jit.stats().fast_hits - before.fast_hits, 1);
        }
    }
    assert_eq!(
        d.jit
            .exit_profile()
            .count(ExitReasonBucket::MemFastMissScalar),
        6
    );
}

#[test]
fn vector_literal_and_pair_respect_fp_controls() {
    use ExitReasonBucket::*;
    let mut d = Diff::new(HostSimdCap::Auto);
    let mut cpu = CpuState::default();
    cpu.x[1] = DATA;
    cpu.v[2] = u128::MAX;
    cpu.v[3] = 0x1234;
    // LDR Q0, PC+4096, STNP Q2,Q3,[X1], LDNP Q4,Q5,[X1]
    let code = [0x9c00_8000, 0xac00_0c22, 0xac40_1424];
    d.start(cpu.clone(), &code);
    assert_eq!(d.run(1).retired, 0);
    assert_eq!(d.jit.exit_profile().count(FpFpenOrFpcrBail), 1);
    cpu.sys.cpacr_el1 = 3 << 20;
    d.start(cpu, &code);
    assert_eq!(d.run(3).retired, 3);
    assert_eq!(d.jit.exit_profile().count(MemFastMissVector), 1);
    assert_eq!(d.jit.stats().fast_hits, 2);
}

#[test]
fn signed_writeback_and_pairs() {
    let mut d = Diff::new(HostSimdCap::Auto);
    let mut cpu = CpuState {
        sp_el1: DATA,
        ..Default::default()
    };
    cpu.x[1] = DATA;
    cpu.x[2] = 0x8081_8283_8485_8687;
    cpu.x[3] = 0x8889_8a8b_8c8d_8e8f;
    let code = [
        STNP,
        0x38c0_2424, // LDRSB W4,[X1],#2
        0x7880_2c25, // LDRSH X5,[X1,#2]!
        0x38df_c026, // LDURSB W6,[X1,#-4]
        0x78df_e027, // LDURSH W7,[X1,#-2]
        0x38bf_6be8, // LDRSB X8,[SP,XZR]
    ];
    d.start(cpu, &code);
    assert_eq!(d.run(6).retired, 6);
    assert_eq!(d.jit.stats().fast_hits, 5);
    assert_eq!(d.jit.state().x[4], 0xffff_ff87);
    assert_eq!(d.jit.state().x[8], 0xffff_ffff_ffff_ff87);
}

#[test]
fn second_element_abort_is_precise_on_a_warm_page() {
    for word in [LDNP, STNP] {
        let mut d = Diff::new(HostSimdCap::Auto);
        let mut cpu = CpuState::default();
        cpu.x[1] = END - 8;
        cpu.x[2] = 123;
        cpu.x[3] = 456;
        cpu.x[4] = 789;
        d.start(cpu, &[LDRSB, word]);
        assert_eq!(d.run(2).retired, 1);
        assert_eq!(d.jit.state().sys.far_el1, END);
        assert_eq!(d.jit.state().sys.elr_el1, 4);
        assert_eq!(d.jit.state().x[4], 789);
        assert_eq!(d.jit.state().x[3], 456);
        assert_eq!(d.jit.stats().fast_misses, 2);
        assert_eq!(
            d.jit.platform().to_bytes()[END as usize - 8],
            if word == STNP { 123 } else { 0 }
        );
    }
}

#[test]
fn stnp_invalidates_code_and_reservations() {
    let mut d = Diff::new(HostSimdCap::Auto);
    let mut cpu = CpuState::default();
    cpu.x[2] = 0x1400_0003_9100_1c00; // Replace ADD #1 with ADD #7.
    d.start(
        cpu.clone(),
        &[0x9100_0400, 0x1400_0003, 0, 0, STNP, 0x17ff_fffb],
    );
    d.run(5);
    assert_eq!(d.jit.state().x[0], 8);
    cpu.x[1] = DATA;
    d.start(cpu, &[LDRSB, 0xc85f_7c24, STNP, 0xc805_7c24]); // LDXR/STXR
    assert_eq!(d.run(4).retired, 4);
    assert_eq!(d.jit.state().x[5], 1);
    assert_eq!(
        d.jit
            .exit_profile()
            .count(ExitReasonBucket::AtomicOrExclusiveFallback),
        3
    );
}

#[test]
fn native_integer_loop_and_warm_pairs() {
    let mut d = Diff::new(HostSimdCap::Auto);
    let mut cpu = CpuState::default();
    cpu.x[1] = DATA;
    cpu.x[2] = 7;
    let code = [
        0x9ac2_0820,
        0x9ac2_0c23,
        0x9ac2_2024,
        0xdac0_1025,
        0x93c2_1c26,
        0x9b22_7c27,
        0x9ba2_7c28,
        0x9b42_7c29,
        0x9bc2_7c2a,
        0x17ff_fff7,
    ];
    d.start(cpu.clone(), &code);
    let n = 4096 * code.len() as u64;
    assert_eq!(d.run(n).retired, n);
    assert_eq!(d.jit.stats().native_retired, n);
    assert_eq!(d.jit.stats().slow_steps, 0);
    d.start(cpu, &[STNP, LDNP, LDRSB, LDRSH, 0x17ff_fffc]);
    d.run(5);
    let before = d.jit.stats();
    assert_eq!(before.fast_misses, 1);
    assert_eq!(d.run(4096 * 5).retired, 4096 * 5);
    let hits = d.jit.stats().fast_hits - before.fast_hits;
    let misses = d.jit.stats().fast_misses - before.fast_misses;
    assert_eq!(hits + misses, 4096 * 4);
    assert!(hits * 1000 >= (hits + misses) * 999);
    println!("pure integer retired={n} slow=0 warm hits={hits} misses={misses}");
}

#[cfg(not(debug_assertions))]
#[test]
fn mixed_release() {
    use std::time::Instant;
    let mut d = Diff::new(HostSimdCap::Auto);
    let mut cpu = CpuState::default();
    cpu.x[1] = DATA;
    cpu.x[2] = 7;
    cpu.x[3] = 0xdead_beef_8000_fedc;
    let code = [
        STNP,
        LDNP,
        LDRSB,
        LDRSH,
        0x9ac2_0868, // UDIV X8,X3,X2
        0x9ac2_0ce9, // SDIV X9,X7,X2
        0x9ac2_210a, // LSLV X10,X8,X2
        0xdac0_114b, // CLZ X11,X10
        0x93c9_1d4c, // EXTR X12,X10,X9,#7
        0xba0c_0063, // ADCS X3,X3,X12
        0x17ff_fff6,
    ];
    d.start(cpu, &code);
    d.run(1024 * code.len() as u64);
    let steps = 100_000 * code.len() as u64;
    let mut times = [(0, 0); 5];
    for t in &mut times {
        let start = Instant::now();
        let a = d.vm.run(steps).unwrap();
        t.0 = start.elapsed().as_nanos();
        let start = Instant::now();
        let b = d.jit.run(steps).unwrap();
        t.1 = start.elapsed().as_nanos();
        d.check(a, b);
        assert_eq!(b.retired, steps);
    }
    assert_eq!(d.jit.stats().slow_steps, 1);
    let mut interp = times.map(|p| p.0);
    let mut jit = times.map(|p| p.1);
    interp.sort_unstable();
    jit.sort_unstable();
    println!(
        "mixed retired/sample={steps} samples=5 median_ns interp={} jit={} speedup={:.2}x",
        interp[2],
        jit[2],
        interp[2] as f64 / jit[2] as f64
    );
    assert!(interp[2] >= 2 * jit[2]);
}
