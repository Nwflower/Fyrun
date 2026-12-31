#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
#![deny(unsafe_code)]

use crate::common::{Bus, LeaseBus};
use fyrun_arm64::*;
use fyrun_jit::*;
use fyrun_types::HostSimdCap::{Auto, Sse2};

fn state() -> CpuState {
    let mut cpu = CpuState::default();
    cpu.sys.cpacr_el1 = 3 << 20;
    cpu.sys.vbar_el1 = 0x1000;
    cpu
}

fn bus(words: &[u32]) -> Bus {
    let mut b = Bus::new(16384);
    for (slot, word) in b.ram.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        slot.copy_from_slice(&word.to_le_bytes());
    }
    b
}

fn parity(cpu: CpuState, words: &[u32]) -> CpuState {
    let b = bus(words);
    let cfg = default_macos_config();
    let budget = words.len() as u64;
    let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, bus(words), 0).unwrap();
    vm.replace_state(cpu.clone()).unwrap();
    let exit = vm.run(budget).unwrap();
    for cap in [Auto, Sse2] {
        let mut jit = Tier1JitEngine::with_arena(cfg, LeaseBus::from_bus(&b), 0, 1 << 20).unwrap();
        jit.set_host_simd_cap(cap);
        jit.replace_state(cpu.clone()).unwrap();
        assert_eq!(jit.run(budget).unwrap(), exit, "{words:x?}");
        assert_eq!(jit.state(), vm.state(), "{words:x?}");
        assert_eq!(exit.retired, budget - u64::from(cpu.sys.cpacr_el1 == 0));
        assert_eq!(jit.stats().native_retired, exit.retired);
        assert_eq!(jit.stats().slow_steps, u64::from(cpu.sys.cpacr_el1 == 0));
    }
    vm.state().clone()
}

fn regs(base: u32, d: u32, n: u32, m: u32) -> u32 {
    base | d | (n << 5) | (m << 16)
}

const UNARY: [u32; 8] = [
    0x4e28_4800,
    0x4e28_5800,
    0x4e28_6800,
    0x4e28_7800,
    0x5e28_0800,
    0x5e28_1800,
    0x5e28_2800,
    0xcec0_8000,
];
const BINARY: [u32; 19] = [
    0x0ee0_e000,
    0x4ee0_e000,
    0x5e00_4000,
    0x5e00_5000,
    0x5e00_6000,
    0xce00_4800,
    0xce20_4800,
    0xce60_8c00,
    0xce80_0000,
    0xce80_fc00,
    0x5e00_0000,
    0x5e00_1000,
    0x5e00_2000,
    0x5e00_3000,
    0xce60_8000,
    0xce60_8400,
    0xce60_8800,
    0x0e20_e000,
    0x4e20_e000,
];

fn randomize(cpu: &mut CpuState, seed: &mut u128) {
    for v in &mut cpu.v {
        *seed ^= *seed << 23;
        *seed ^= *seed >> 17;
        *seed ^= *seed << 26;
        *v = *seed;
    }
}

#[test]
fn random_high_vectors_and_aliases() {
    let mut seed = 0x47ac_49be_5e32_7ac1;
    let mut cpu = state();
    // One independent destination per opcode keeps every result observable.
    for i in 0..128 {
        randomize(&mut cpu, &mut seed);
        let mut words = vec![];
        for (k, base) in UNARY.into_iter().chain(BINARY).enumerate() {
            let d = (k as u32 + 16) % 32;
            let n = 11;
            let m = 12;
            let (n, m) = match i % 5 {
                0 => (n, m),
                1 => (d, m),
                2 => (n, d),
                3 => (n, n),
                _ => (d, d),
            };
            words.push(regs(base, d, n, if UNARY.contains(&base) { 0 } else { m }));
        }
        parity(cpu.clone(), &words);
    }
    for (d, n, m) in [
        (31, 16, 29),
        (16, 16, 29),
        (29, 16, 29),
        (31, 16, 16),
        (18, 16, 29),
        (18, 18, 18),
    ] {
        for base in UNARY.into_iter().chain(BINARY) {
            randomize(&mut cpu, &mut seed);
            parity(
                cpu.clone(),
                &[regs(base, d, n, if UNARY.contains(&base) { 0 } else { m })],
            );
        }
    }
}

#[test]
fn dirty_eviction_sha_scratch_and_all_rotations() {
    let mut cpu = state();
    randomize(&mut cpu, &mut 0x8765_4321);
    let mut words = vec![];
    for i in 0..16 {
        words.push(regs(0xce00_0400, i + 16, i + 16, i));
    }
    words.extend([0x5e12_4230, 0x5e15_5293, 0x5e18_62f6]);
    for i in 0..16 {
        words.push(regs(0xce20_0800, i, i + 16, 31 - i));
    }
    parity(cpu.clone(), &words);
    for chunk in 0..4 {
        let rotates = (0..16)
            .map(|i| regs(0xce80_0000 | ((chunk * 16 + i) << 10), 16 + i, i, 31 - i))
            .collect::<Vec<_>>();
        parity(cpu.clone(), &rotates);
    }
}

#[test]
fn fpen_and_staged_flags() {
    for base in UNARY.into_iter().chain(BINARY) {
        let word = regs(base, 31, 16, if UNARY.contains(&base) { 0 } else { 29 });
        let mut cpu = state();
        cpu.sys.cpacr_el1 = 0;
        let trap = parity(cpu.clone(), &[0xf100_001f, word]);
        assert_eq!(trap.sys.esr_el1 >> 26, 7);
        assert_eq!(trap.sys.elr_el1, 4);
        assert_eq!(trap.sys.spsr_el1 >> 28, 6);
        cpu.sys.cpacr_el1 = 3 << 20;
        for x in [0, 1] {
            cpu.x[..3].copy_from_slice(&[x, 13, 27]);
            let out = parity(cpu.clone(), &[0xf100_001f, word, 0x9a82_0023]);
            assert_eq!(out.x[3], if x == 0 { 13 } else { 27 });
        }
    }
}

#[test]
fn aesmc_all_byte_values_per_position() {
    for base in (0..256).step_by(16) {
        let mut cpu = state();
        let mut code = vec![];
        for (i, v) in cpu.v[..16].iter_mut().enumerate() {
            *v = u128::from_le_bytes(std::array::from_fn(|j| (base + i + 17 * j) as u8));
            code.push(regs(0x4e28_6800, 16 + i as u32, i as u32, 0));
        }
        parity(cpu, &code);
    }
}

#[test]
fn fips197_aes128() {
    let mut cpu = state();
    // Expanded keys for the FIPS 197 000102...0f example, in printed byte order.
    let keys: [u128; 11] = [
        0x000102030405060708090a0b0c0d0e0f,
        0xd6aa74fdd2af72fadaa678f1d6ab76fe,
        0xb692cf0b643dbdf1be9bc5006830b3fe,
        0xb6ff744ed2c2c9bf6c590cbf0469bf41,
        0x47f7f7bc95353e03f96c32bcfd058dfd,
        0x3caaa3e8a99f9deb50f3af57adf622aa,
        0x5e390f7df7a69296a7553dc10aa31f6b,
        0x14f9701ae35fe28c440adf4d4ea9c026,
        0x47438735a41c65b9e016baf4aebf7ad2,
        0x549932d1f08557681093ed9cbe2c974e,
        0x13111d7fe3944a17f307a78b4d2b30c5,
    ];
    cpu.v[..11].copy_from_slice(&keys.map(u128::swap_bytes));
    let plain = 0x00112233445566778899aabbccddeeffu128.swap_bytes();
    cpu.v[31] = plain;
    let mut enc = vec![];
    for key in 0..10 {
        enc.push(regs(0x4e28_4800, 31, key, 0));
        if key < 9 {
            enc.push(regs(0x4e28_6800, 31, 31, 0));
        }
    }
    enc.push(regs(0x6e20_1c00, 31, 31, 10));
    let mut cipher = parity(cpu, &enc);
    assert_eq!(
        cipher.v[31],
        0x69c4e0d86a7b0430d8cdb78070b4c55au128.swap_bytes()
    );
    cipher.pc = 0;
    let mut dec = vec![regs(0x4e28_5800, 31, 10, 0)];
    for key in (1..10).rev() {
        dec.push(regs(0x6e20_1c00, 31, 31, key));
        dec.push(regs(0x4e28_7800, 31, 31, 0));
        dec.push(regs(0x4e28_5800, 31, 30, 0)); // V30 is zero
    }
    dec.push(regs(0x6e20_1c00, 31, 31, 0));
    assert_eq!(parity(cipher, &dec).v[31], plain);
}

#[test]
fn warm_block_throughput() {
    use std::time::Instant;
    for (name, word) in [("SHA256H", 0x5e02_4020), ("AESE", 0x4e28_4820)] {
        let mut words = vec![word; 32];
        words.push(0x17ff_ffe0); // B -128
        let b = bus(&words);
        let mut cpu = state();
        randomize(&mut cpu, &mut 0x1234_5678);
        let run = |cap| {
            let mut jit = Tier1JitEngine::with_arena(
                default_macos_config(),
                LeaseBus::from_bus(&b),
                0,
                1 << 20,
            )
            .unwrap();
            jit.set_host_simd_cap(cap);
            jit.replace_state(cpu.clone()).unwrap();
            jit.run(33).unwrap();
            let loops = if cfg!(debug_assertions) { 4 } else { 1024 };
            let mut samples = [0.; 5];
            for ns in &mut samples {
                let start = Instant::now();
                let exit = jit.run(33 * loops).unwrap();
                *ns = start.elapsed().as_secs_f64() * 1e9 / (32 * loops) as f64;
                assert_eq!(exit.retired, 33 * loops);
            }
            assert_eq!(jit.stats().slow_steps, 0);
            samples.sort_by(f64::total_cmp);
            (samples[2], jit.state().clone())
        };
        let (scalar, s) = run(Sse2);
        let (auto, a) = run(Auto);
        assert_eq!(a, s);
        eprintln!(
            "{name} median ns/op Sse2={scalar:.3} Auto={auto:.3} ratio={:.2}",
            scalar / auto
        );
    }
}
