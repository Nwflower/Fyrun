#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
#[cfg(not(debug_assertions))]
use super::workload;

use crate::common::{Asm, RAM_BASE, write_words};
use crate::common::{Bus, LeaseBus};
use fyrun_arm64::{pauth_fast::*, *};
use fyrun_jit::Tier1JitEngine;
use fyrun_machine_arm64::{Arm64Machine, Arm64MachineConfig};
#[cfg(not(debug_assertions))]
use fyrun_types::HostSimdCap;
use fyrun_types::HostSimdCap::{Auto, Sse2};
#[cfg(not(debug_assertions))]
use std::hint::black_box;
#[cfg(not(debug_assertions))]
use std::time::Instant;

// Avanzi, The QARMA Block Cipher Family, Appendix A.1, QARMA64_5 with sigma2.
const KEY: u128 = 0x84be85ce9804e94b_ec2802d4e0a488e9;
const DATA: u64 = 0xfb623599da6e8127;
const MOD: u64 = 0x477d469dec0b8762;
const ANSWER: u64 = 0xc003b93999b33765;

#[test]
fn raw_vectors_basis_and_full_tags() {
    println!("host SSSE3={}", is_x86_feature_detected!("ssse3"));
    for bit in 0..64 {
        assert_eq!(mix(Sse2, 1 << bit), mix(Auto, 1 << bit));
    }
    let mut scalar = Qarma5Cache::<0>::new(Sse2);
    let mut vector = Qarma5Cache::<0>::new(Auto);
    let mut cached = Qarma5Cache::<128>::new(Auto);
    let mut large = Qarma5Cache::<256>::new(Auto);
    let mut portable = Qarma5Cache::<64>::new(Sse2);
    let mut check = |x, m, k| {
        let expected = scalar.compute(x, m, k);
        assert_eq!(vector.compute(x, m, k), expected);
        for _ in 0..2 {
            assert_eq!(cached.compute(x, m, k), expected);
            assert_eq!(portable.compute(x, m, k), expected);
            assert_eq!(large.compute(x, m, k), expected);
        }
        expected
    };
    assert_ne!(check(0, 0, 0), 0);
    assert_eq!(check(DATA, MOD, KEY), ANSWER);
    for bit in 0..128 {
        check(DATA, MOD, KEY ^ (1 << bit));
        assert_eq!(check(DATA, MOD, KEY), ANSWER);
    }
    check(u64::MAX, u64::MAX, u128::MAX);
    // Each change leaves the index unchanged. The modifier and original
    // must be compared independently, even when their low bits match.
    check(DATA ^ (1 << 60), MOD, KEY);
    assert_eq!(check(DATA, MOD, KEY), ANSWER);
    check(DATA, MOD ^ (1 << 40), KEY);
    assert_eq!(check(DATA, MOD, KEY), ANSWER);
    check(DATA ^ 1, MOD ^ 1u64.rotate_right(17), KEY);
    assert_eq!(check(DATA, MOD, KEY), ANSWER);
    let mut seed = 0x5902_357d_f6a4_b139u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for _ in 0..16_384 {
        check(
            next(),
            next(),
            (u128::from(next()) << 64) | u128::from(next()),
        );
    }
}

fn config() -> Arm64ExecConfig {
    Arm64ExecConfig {
        pauth_policy: PauthPolicy::FullQarma5,
        ..default_macos_config()
    }
}

fn pair(words: &[u32]) -> (Tier1JitEngine<LeaseBus>, Interpreter<Bus>) {
    let mut bus = Bus::new(8192);
    for (bytes, word) in bus.ram.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        bytes.copy_from_slice(&word.to_le_bytes());
    }
    let jit = Tier1JitEngine::with_arena(config(), LeaseBus::from_bus(&bus), 0, 65536).unwrap();
    let vm = Interpreter::new(config(), TranslationMode::SoftTlb, bus, 0).unwrap();
    (jit, vm)
}

#[test]
fn hits_reapply_layout_enable_poison_and_pacga_mask() {
    let mut words = Vec::new();
    for op in 0..8 {
        words.push(0xdac10020 | (op << 10)); // X0, X1
    }
    words.extend([0xdac143e0, 0xdac147e0, 0x9ac23020]); // XPACI, XPACD, PACGA
    let (mut jit, mut vm) = pair(&words);
    for cap in [Auto, Sse2, Auto] {
        jit.set_host_simd_cap(cap);
        let mut run = |op: u64, ptr, tcr, enabled| {
            let mut cpu = CpuState {
                pc: op * 4,
                ..Default::default()
            };
            cpu.keys = PauthKeys {
                ia: KEY,
                ib: KEY,
                da: KEY,
                db: KEY,
                ga: KEY,
            };
            cpu.sys.tcr_el1 = tcr;
            cpu.sys.sctlr_el1 = if enabled { 0xc800_2000 } else { 0 };
            cpu.x[..3].copy_from_slice(&[ptr, if op == 10 { DATA } else { MOD }, MOD]);
            jit.replace_state(cpu.clone()).unwrap();
            vm.replace_state(cpu).unwrap();
            assert_eq!(jit.run(1).unwrap(), vm.run(1).unwrap());
            assert_eq!(jit.state(), vm.state());
            jit.state().x[0]
        };
        for class in 0..4 {
            for upper in [false, true] {
                for tbi in [false, true] {
                    let ptr = if upper { 0xffff_ffff_ffff_1234 } else { 0x1234 };
                    let tcr = 25 | (20 << 16) | (u64::from(tbi) << (37 + u32::from(upper)));
                    let top = if tbi { 55 } else { 63 };
                    let signed = run(class, ptr, tcr, true);
                    assert_eq!(run(class + 4, signed, tcr, true), ptr);
                    let bad = run(class + 4, signed ^ (1 << 50), tcr, true);
                    assert_eq!((bad >> (top - 2)) & 3, 1 + (class & 1));
                    assert_eq!(
                        run(class, ptr ^ (1 << 50), tcr, true),
                        signed ^ (1 << (top - 1))
                    );
                    assert_eq!(run(8 + class / 2, signed, tcr, false), ptr);
                    assert_eq!(run(class, ptr, tcr, false), ptr);
                    assert_eq!(run(class + 4, signed, tcr, false), signed);
                }
            }
        }
        for _ in 0..2 {
            assert_eq!(run(10, 0, 0, false), ANSWER & 0xffff_ffff_0000_0000);
        }
    }
    assert_eq!(jit.stats().slow_steps, 0);
}

#[test]
fn msr_changes_each_half_between_identical_signs() {
    let mut a = Asm::new();
    for rd in 4..7 {
        if rd > 4 {
            a.msr(0xc108 + rd - 5, rd as u8 + 3);
        }
        a.emit(0xdac10020 | u32::from(rd));
    }
    let (mut jit, mut vm) = pair(&a.finish());
    let mut cpu = CpuState::default();
    cpu.sys.sctlr_el1 = 1 << 31;
    cpu.x[1] = MOD;
    cpu.x[4..7].fill(0x1234);
    cpu.x[8] = KEY as u64;
    cpu.x[9] = (KEY >> 64) as u64;
    jit.replace_state(cpu.clone()).unwrap();
    vm.replace_state(cpu).unwrap();
    assert_eq!(jit.run(5).unwrap(), vm.run(5).unwrap());
    assert_eq!(jit.state(), vm.state());
    assert_eq!(jit.state().keys.ia, KEY);
    assert_ne!(jit.state().x[4], jit.state().x[5]);
    assert_ne!(jit.state().x[5], jit.state().x[6]);
}

fn machine(cpus: u16) -> Arm64Machine {
    let mut cfg = Arm64MachineConfig::vmapple(16 << 20).with_vcpus(cpus);
    cfg.exec_config = config();
    Arm64Machine::new(cfg).unwrap()
}

fn signing_state(m: &Arm64Machine) -> CpuState {
    let mut cpu = m.initial_cpu_state();
    cpu.pc = RAM_BASE;
    cpu.x[1] = MOD;
    cpu.x[4] = 0x1234;
    cpu.sys.sctlr_el1 = 3 << 30;
    cpu
}

fn signed(key: u128) -> u64 {
    let raw = Qarma5Cache::<0>::new(Sse2).compute(0x1234, MOD, key);
    (raw & 0xff7f_0000_0000_0000) | 0x1234
}

#[test]
fn guest_pac_hvc_between_identical_b_signs() {
    let m = machine(1);
    // Keep X1 fixed as both B-key diversifier and PAC modifier.
    write_words(m.memory(), RAM_BASE, &[0xdac10424, 0xd4000002, 0xdac10425]);
    let mut cpu = signing_state(&m);
    cpu.x[0] = 0xc1000003;
    cpu.x[5] = cpu.x[4];
    let mut jit = Tier1JitEngine::new(config(), m, 0).unwrap();
    jit.replace_state(cpu).unwrap();
    assert_eq!(jit.run(3).unwrap().retired, 3);
    let s = jit.state();
    assert_eq!(s.x[0], 0);
    assert_ne!(s.keys.ib, 0);
    assert_eq!(s.x[4], signed(0));
    assert_eq!(s.x[5], signed(s.keys.ib));
    assert_ne!(s.x[4], s.x[5]);
}

#[test]
fn restore_then_rollback_on_same_engine() {
    let m = machine(1);
    write_words(m.memory(), RAM_BASE, &[0xdac10024]);
    let mut cpu = signing_state(&m);
    let a = m.save_vmstate(&cpu).unwrap();
    cpu.keys.ia = KEY;
    let b = m.save_vmstate(&cpu).unwrap();
    let mut jit = Tier1JitEngine::new(config(), m, 0).unwrap();
    assert_ne!(signed(0), signed(KEY));
    for (snapshot, key) in [(&a, 0), (&b, KEY), (&a, 0)] {
        let restored = jit.platform().restore_vmstate(snapshot).unwrap();
        assert_eq!(restored.keys.ia, key);
        jit.replace_state(restored).unwrap();
        assert_eq!(jit.run(1).unwrap().retired, 1);
        assert_eq!(jit.state().x[4], signed(key));
    }
}

#[test]
fn cpu_on_delivers_live_key_to_warm_secondary() {
    let m = machine(2);
    write_words(m.memory(), RAM_BASE, &[0xdac10024, 0xd4000002]);
    let mut cpu = signing_state(&m);
    let mut ap = Tier1JitEngine::new(config(), m.vcpu_platform(1).unwrap(), 1).unwrap();
    ap.replace_state(cpu.clone()).unwrap();
    ap.run(1).unwrap();
    assert_eq!(ap.state().x[4], signed(0));
    let mut primary = cpu.clone();
    primary.pc += 4;
    primary.x[..4].copy_from_slice(&[0xc4000003, 1, RAM_BASE, 42]);
    primary.keys.ia = KEY;
    let mut boot = Tier1JitEngine::new(config(), m, 0).unwrap();
    boot.replace_state(primary).unwrap();
    boot.run(1).unwrap();
    assert_eq!(boot.state().x[0], 0);
    let start = boot
        .platform()
        .psci()
        .take_secondary_start(1)
        .unwrap()
        .unwrap();
    assert_eq!(start.keys.ia, KEY);
    cpu.keys = start.keys;
    cpu.pc = start.entry;
    cpu.x[0] = start.context_id;
    ap.replace_state(cpu).unwrap();
    ap.run(1).unwrap();
    assert_eq!(ap.state().x[4], signed(KEY));
}

#[cfg(not(debug_assertions))]
fn time_raw<const N: usize>(cap: HostSimdCap, span: u64) -> (f64, u64) {
    let mut hash = Qarma5Cache::<N>::new(cap);
    let mut samples = [0.; 5];
    let mut sum = 0u64;
    let mut prior = DATA;
    const CALLS: u64 = 200_000;
    for ns in &mut samples {
        let start = Instant::now();
        for i in 0..CALLS {
            let addr = if span == 0 {
                prior // a dependent chain measures latency rather than independent throughput
            } else {
                DATA.wrapping_add((i & (span - 1)) << 14)
            };
            let result = hash.compute(black_box(addr), black_box(MOD), black_box(KEY));
            prior = black_box(result);
            sum = sum.wrapping_add(prior);
        }
        *ns = start.elapsed().as_secs_f64() * 1e9 / CALLS as f64;
    }
    samples.sort_by(f64::total_cmp);
    (samples[2], sum)
}

#[cfg(not(debug_assertions))]
#[test]
fn release_attribution() {
    for span in [0, 1, 64, 128, 256, 262144] {
        let (scalar, sum) = time_raw::<0>(Sse2, span);
        let (simd, check) = time_raw::<0>(Auto, span);
        assert_eq!(sum, check);
        for (slots, (cache, a), (both, b)) in [
            (64, time_raw::<64>(Sse2, span), time_raw::<64>(Auto, span)),
            (
                128,
                time_raw::<128>(Sse2, span),
                time_raw::<128>(Auto, span),
            ),
            (
                256,
                time_raw::<256>(Sse2, span),
                time_raw::<256>(Auto, span),
            ),
        ] {
            assert_eq!((a, b), (sum, sum));
            println!(
                "span={span} slots={slots} scalar={scalar:.3} simd={simd:.3} cache={cache:.3} both={both:.3} ns/op"
            );
        }
    }
}

#[cfg(not(debug_assertions))]
#[test]
fn release_jit_workloads() {
    let mut words = [0xd503233f, 0xd50323bf].repeat(4);
    words.extend([0xf1000442, 0x54fffee1]); // SUBS X2,X2,#1 and B.NE -36
    let (mut jit, _) = pair(&words);
    let mut cpu = CpuState::default();
    cpu.sys.sctlr_el1 = 1 << 31;
    cpu.sp_el1 = 0x41000000;
    cpu.x[30] = 0x40080000;
    cpu.x[2] = 1_000_001;
    jit.replace_state(cpu).unwrap();
    jit.run(10).unwrap();
    let mut samples = [0.; 5];
    for ns in &mut samples {
        let start = Instant::now();
        assert_eq!(jit.run(2_000_000).unwrap().retired, 2_000_000);
        *ns = start.elapsed().as_secs_f64() * 1e9 / 1_600_000.;
    }
    samples.sort_by(f64::total_cmp);
    assert_eq!(jit.state().x[30], 0x40080000);
    assert_eq!(jit.state().x[2], 0);
    assert_eq!(jit.stats().slow_steps, 0);
    println!("PauthStress {:.3} ns/PAuth", samples[2]);
    for (kind, (name, _)) in workload::KINDS.into_iter().enumerate() {
        for ns in &mut samples {
            let (_, elapsed, n, stats) = workload::compare(kind, 0, 256);
            *ns = elapsed.as_secs_f64() * 1e9 / n as f64;
            assert!(stats.fast_hits > 0);
        }
        samples.sort_by(f64::total_cmp);
        println!("{name} {:.3} ns/insn", samples[2]);
    }
}
