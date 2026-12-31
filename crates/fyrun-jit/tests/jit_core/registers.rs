#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]

use crate::common::{Bus, LeaseBus};
use fyrun_arm64::*;
use fyrun_jit::*;
use fyrun_types::{BusAccessResult, Gpa};

const DATA: u64 = 4096;
const LDR: u32 = 0xf940_0022; // X2,[X1]
const STR: u32 = 0xf900_0022;

struct Diff {
    jit: Tier1JitEngine<LeaseBus>,
    vm: Interpreter<LeaseBus>,
}

fn cpu() -> CpuState {
    let mut s = CpuState {
        x: std::array::from_fn(|i| i as u64 + 1),
        sp_el1: DATA + 128,
        ..Default::default()
    };
    s.x[1] = DATA;
    s.sys.cpacr_el1 = 3 << 20;
    s
}

impl Diff {
    fn new() -> Self {
        Self::with_config(default_macos_config())
    }
    fn with_config(config: Arm64ExecConfig) -> Self {
        let image = Bus::new(8192);
        let jit = Tier1JitEngine::with_arena(config, LeaseBus::from_bus(&image), 0, 65536).unwrap();
        let vm = Interpreter::new_with_pauth(
            config,
            TranslationMode::SoftTlb,
            LeaseBus::from_bus(&image),
            0,
        )
        .unwrap();
        Self { jit, vm }
    }
    fn start(&mut self, s: CpuState, words: &[u32]) {
        let bytes: Vec<_> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        for p in [self.jit.platform_mut(), self.vm.platform_mut()] {
            assert_eq!(p.write(Gpa(0), &bytes).unwrap(), BusAccessResult::Handled);
        }
        self.jit.replace_state(s.clone()).unwrap();
        self.vm.replace_state(s).unwrap();
    }
    fn check(&self) {
        assert_eq!(self.jit.state(), self.vm.state());
        assert_eq!(
            self.jit.platform().to_bytes(),
            self.vm.platform().to_bytes()
        );
    }
    fn run(&mut self, n: u64) -> u64 {
        let a = self.vm.run(n).unwrap();
        let b = self.jit.run(n).unwrap();
        assert_eq!(a, b);
        self.check();
        b.retired
    }
}

#[cfg(not(debug_assertions))]
#[test]
fn synthetic_mixed_release() {
    use std::time::Instant;
    for width in [4, 6, 8] {
        // Recurring accumulator dependencies with a reload between rounds.
        let mut words = Vec::new();
        for _ in 0..2 {
            words.push(LDR);
            for r in 3..=width {
                words.push(0x8b00_0000 | (r << 16) | (2 << 5) | 2); // ADD X2,X2,Xr
                words.push(0xca02_0000 | (r << 5) | r); // EOR Xr,Xr,X2
            }
            words.push(STR);
        }
        words.push(0x1400_0000 | (0x0400_0000 - words.len() as u32));
        let len = words.len() as u64;
        let mut d = Diff::new();
        d.start(cpu(), &words);
        assert_eq!(d.run(len * 1024), len * 1024);
        let before = d.jit.stats();
        let mut chained = [0; 9];
        let mut entries = [0; 9];
        const LOOPS: u64 = 250_000;
        const CALLS: u64 = 10_000;
        for (chain, entry) in chained.iter_mut().zip(&mut entries) {
            let start = Instant::now();
            let out = d.jit.run(len * LOOPS).unwrap();
            *chain = start.elapsed().as_nanos();
            assert_eq!(out.retired, len * LOOPS);
            let start = Instant::now();
            for _ in 0..CALLS {
                assert_eq!(d.jit.run(len).unwrap().retired, len);
            }
            *entry = start.elapsed().as_nanos();
        }
        let after = d.jit.stats();
        assert_eq!(after.fast_hits - before.fast_hits, 4 * 9 * (LOOPS + CALLS));
        assert_eq!(after.slow_steps, before.slow_steps);
        assert_eq!(after.compiled_blocks, before.compiled_blocks);
        chained.sort_unstable();
        entries.sort_unstable();
        println!(
            "synthetic width={width} retired/sample={} samples=9 chain_ns={} entry_ns={} calls={CALLS} hits={} slow=0",
            len * LOOPS,
            chained[4],
            entries[4],
            after.fast_hits - before.fast_hits
        );
    }
}

fn random(seed: &mut u64) -> u64 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed
}

#[test]
fn randomized_mixed_blocks() {
    let mut d = Diff::new();
    let mut seed = 0xc325_5150_cc13_b891u64;
    const CASES: u64 = 50_000;
    let mut written = 0u32;
    for case in 0..CASES {
        let mut s = cpu();
        s.x = std::array::from_fn(|_| random(&mut seed));
        s.sp_el1 += random(&mut seed) & 0xf0;
        s.v = std::array::from_fn(|_| u128::from((random(&mut seed) as i32 as f64).to_bits()));
        s.pstate.nzcv = random(&mut seed) as u8 & 15;
        let mut words = vec![
            0xf900_03ff, // STR XZR,[SP] populates the page
            0x9100_43ff, // ADD SP,SP,#16
            0x1e62_2820, // FADD D0,D1,D2
            0x4ea1_8400, // ADD V0.4S,V0.4S,V1.4S
        ];
        for i in 0..16 {
            let bits = random(&mut seed) as u32;
            let rd = bits & 31;
            let rn = (bits >> 5) & 31;
            let rm = (bits >> 16) & 31;
            written |= 1 << rd;
            let fields = (rm << 16) | (rn << 5) | rd;
            let op = [
                0x8b00_0000,
                0xeb00_0000,
                0xca00_0000,
                0x0b00_0000,
                0x9ac0_2000,
                0x9a00_0000,
                0xba00_0000,
                0x9ac0_0800,
            ][(bits >> 24 & 7) as usize];
            words.push(op | fields);
            match i {
                2 => words.push(0xf900_03e0 | rd), // STR
                3 => words.push(0xf940_03e0 | rm), // LDR
                7 => {
                    let second = (rd + 1) & 31;
                    words.push(0xa900_03e0 | (rn << 10) | rm); // STP
                    words.push(0xa940_03e0 | (second << 10) | rd); // LDP
                    words.push(0x8b00_0000 | (second << 16) | (rd << 5) | rd);
                }
                10 => words.push(0xfa40_0000 | (bits & 0x001f_f3ef)), // CCMP
                11 => words.push(0x9ac0_2000 | fields),               // LSLV
                13 => words.push(0x6e20_1c00 | fields),               // EOR V
                _ => {}
            }
        }
        words.push(0xf940_03ff); // LDR XZR,[SP]
        words.push(0x5400_0040 | (case as u32 & 15));
        d.start(s, &words);
        let before = d.jit.stats();
        let n = words.len() as u64;
        assert_eq!(d.run(n), n, "case={case} {words:x?}");
        let after = d.jit.stats();
        assert_eq!(
            after.native_retired - before.native_retired,
            n - 1,
            "{words:x?}"
        );
        assert_eq!(after.fast_hits - before.fast_hits, 5);
        assert_eq!(after.fast_misses - before.fast_misses, 1);
    }
    assert_eq!(written, u32::MAX);
    println!("randomized mixed EXECUTED={CASES} discrepancies=0");
}

#[test]
fn precise_guard_state_before_and_after_interpretation() {
    // Read a cold translation, cross the last mapped page, bail on NaN/FPCR,
    // reject a misaligned LSE, dispatch SVE, or force an unprivileged read.
    for (op, addr, fpcr, retired, misses) in [
        (0xf940_0104, 0, 0, 1, 2),        // LDR X4,[X8]
        (0xa940_1504, 8192 - 8, 0, 0, 2), // LDP X4,X5,[X8]
        (0x1e62_2820, 0, 0, 1, 1),
        (0x1e62_2820, 0, 1 << 22, 1, 1),
        (0xf8e4_0105, DATA + 1, 0, 0, 1), // LDADDAL X4,X5,[X8]
        (0x04a0_0000, 0, 0, 0, 1),
        (0xf840_0824, 0, 0, 1, 1), // LDTR X4,[X1]
    ] {
        let mut s = cpu();
        s.x[8] = addr;
        s.x[3] = u64::MAX;
        s.v[0] = 123;
        s.v[1] = 0x7ff8_0000_dead_beef;
        s.v[2] = 1f64.to_bits().into();
        s.fpcr = fpcr;
        let words = [
            STR,
            LDR,
            0x9100_1c45, // ADD X5,X2,#7
            0x4ea1_8400, // dirty V0
            0xb100_0464, // ADDS X4,X3,#1 => Z,C
            op,
            0x9100_8484,
            0x4ea1_8400,
            STR,
        ];
        let mut d = Diff::new();
        d.start(s.clone(), &words);
        assert_eq!(d.run(1), 1);
        // Observe the raw native return before the faulting instruction
        // (which can itself overwrite V0, X4/X5 or PSTATE) is retried.
        let (count, preserved) = d.jit.run_one_block_checking_xmm(8).unwrap();
        assert_eq!((count, preserved), (4, true), "{op:x}");
        assert_eq!(d.vm.run(4).unwrap().retired, 4);
        assert_eq!(d.jit.stats().fast_hits, 1);
        d.check();
        assert_eq!(d.jit.state().pstate.nzcv, 6);
        assert_ne!(d.jit.state().v[0], 123);
        let mut d = Diff::new();
        d.start(s, &words);
        assert_eq!(d.run(6), 5 + retired, "{op:x}");
        let stats = d.jit.stats();
        assert_eq!(
            (
                stats.native_retired,
                stats.fast_hits,
                stats.fast_misses,
                stats.slow_steps
            ),
            (4, 1, misses, 2),
            "{op:x}"
        );
    }
}

#[test]
fn chain_backedges_commit_gprs_and_vectors() {
    for back in [0x17ff_fffa, 0xd61f_0120] {
        // B -24, BR X9
        let mut s = cpu();
        s.x[9] = 0;
        s.v[1] = 1;
        let mut d = Diff::new();
        d.start(
            s,
            &[
                0x9100_0400, // ADD X0,X0,#1
                0x4ea1_8400, // ADD V0.4S,V0.4S,V1.4S
                0x1400_0001,
                0x8b00_0042, // ADD X2,X2,X0
                STR,
                LDR,
                back,
            ],
        );
        assert_eq!(d.run(7002), 7002);
        assert_eq!(d.jit.state().x[0], 1002);
        assert_eq!(d.jit.state().v[0], 1001);
        assert!(d.jit.stats().chained_transitions > 0);
        assert_eq!(d.jit.stats().fast_hits, 1999);
    }
}

#[test]
fn abi_sentinels_and_helper_boundaries() {
    let mut words: Vec<u32> = (0..12).map(|r| 0x9100_0400 | r << 5 | r).collect();
    words.push(0x4ea1_8400);
    let mut s = cpu();
    s.v[1] = 0x0f0a_0304_0102;
    let mut d = Diff::new();
    d.start(s.clone(), &words);
    let n = words.len() as u64;
    assert_eq!(d.jit.run_one_block_checking_xmm(n).unwrap(), (n, true));
    assert_eq!(d.vm.run(n).unwrap().retired, n);
    d.check();
    words.extend([
        0x4e01_2002, // TBL with two registers always uses the helper
        0x8b09_0108, // read cached values after the helper
        0xdac1_43e8, // XPACI X8
        0x8b08_014b, // X11 = X10 + X8
        0x4ea2_8401,
    ]);
    s.x[8] = 0xabcd_0000_1234_5678;
    d.start(s, &words);
    assert_eq!(d.run(words.len() as u64), words.len() as u64);
    assert_eq!(d.jit.stats().slow_steps, 0);
}

#[test]
fn exclusive_reservation_exits_before_store_or_lse() {
    for op in [STR, 0xf8e2_0026] {
        let mut d = Diff::new();
        let mut s = cpu();
        s.v[1] = 7;
        let words = [
            STR,
            0xc85f_fc20, // LDAXR X0,[X1] activates monitor
            LDR,
            0x4ea1_8400,
            0xb100_0442, // dirty V0, ADDS X2,X2,#1
            op,
            0xc803_fc22, // STLXR must fail after the intervening write
        ];
        d.start(s, &words);
        assert_eq!(d.run(7), 7);
        let stats = d.jit.stats();
        assert_eq!(stats.fast_hits, 1);
        assert_eq!(stats.native_retired, 3);
        assert_eq!(d.jit.state().x[3], 1);
    }
}

#[test]
fn scalar_replay_and_coalesced_path_rejoin_under_pressure() {
    // The second run straddles the code/data boundary. Both translations
    // are warmed with loads, so replay must rejoin with the same live map.
    for base in [DATA + 64, DATA - 8] {
        let mut s = cpu();
        s.x[1] = base;
        let mut words = vec![LDR, LDR | (1 << 10)];
        for r in 3..=14 {
            words.push(0x9100_0400 | r << 5 | r);
        }
        for r in 3..=14 {
            words.push(0xf940_0020 | (r - 3) << 10 | r);
        }
        words.extend([0x8b0e_01a0, 0x8b04_0062]);
        let mut d = Diff::new();
        d.start(s, &words);
        assert_eq!(d.run(words.len() as u64), words.len() as u64);
        assert_eq!(d.jit.stats().fast_hits, if base < DATA { 12 } else { 13 });
    }
}

#[test]
fn dependent_stores_commit_each_prefix_and_keep_base_live() {
    let code = [LDR, 0x8b03_0042, STR, 0x8b03_0042, STR, 0x1400_0001];
    for budget in [3, 4, 6] {
        let mut d = Diff::new();
        d.start(cpu(), &code);
        assert_eq!(d.run(budget), budget);
        let x = &d.jit.state().x;
        assert_eq!(
            (x[1], x[2], x[3]),
            (DATA, if budget == 3 { 4 } else { 8 }, 4)
        );
        let stored = if budget == 6 { 8u64 } else { 4u64 };
        assert_eq!(
            &d.jit.platform().to_bytes()[4096..4104],
            &stored.to_le_bytes()
        );
        assert!(d.jit.stats().fast_hits > 0);
    }
}

#[test]
fn pinned_values_through_vector_and_pointer_helpers() {
    let mut d = Diff::with_config(Arm64ExecConfig {
        pauth_policy: PauthPolicy::FullQarma5,
        ..default_macos_config()
    });
    d.jit.set_host_simd_cap(fyrun_types::HostSimdCap::Sse2);
    let mut s = cpu();
    s.sys.sctlr_el1 |= 1 << 31;
    s.keys.ia = 0x1234_5678_abcd;
    let words = [
        0xd100_43ff, // SUB SP,SP,#16
        0x9100_0400, // ADD X0,X0,#1
        0x4e08_0c00, // DUP V0.2D,X0
        0x4e01_2002, // TBL V2.16B,{V0,V1},V1.16B (helper)
        0x9100_0403, // ADD X3,X0,#1
        0x4e28_4840, // AESE V0.16B,V2.16B (SSE2 helper)
        0x9100_0404, // ADD X4,X0,#1
        0x4e08_3c40, // UMOV X0,V2.D[0]
        0xdac1_03e0, // PACIA X0,SP
    ];
    d.start(s, &words);
    assert_eq!(d.run(9), 9);
    assert_eq!(&d.jit.state().x[3..=4], &[3, 3]);
    assert_eq!(d.jit.stats().slow_steps, 0);
}

#[test]
fn disabled_fp_cold_exit_preserves_pins_and_dirty_prefix() {
    let mut s = cpu();
    s.sys.cpacr_el1 = 0;
    let mut d = Diff::new();
    d.start(s, &[0x9100_43ff, 0x9100_0400, 0xb100_0403, 0x4ea1_8400]);
    assert_eq!(d.jit.run_one_block_checking_xmm(4).unwrap(), (3, true));
    assert_eq!(d.vm.run(3).unwrap().retired, 3);
    d.check();
    d.run(1);
}
