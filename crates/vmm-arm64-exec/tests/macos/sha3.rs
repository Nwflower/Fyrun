#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
#![deny(unsafe_code)]

use crate::common::{Bus, LeaseBus};
use vmm_arm64_exec::jit::Tier1JitEngine;
use vmm_arm64_exec::{
    CpuState, DecodeFault, ExitReason, Instruction, Interpreter, IsaExt, MemExt, TranslationMode,
    decode, default_macos_config,
};

// LLVM MC 23.1.6, D=23 N=6 M=1 A=18, XAR #63.
const WORDS: [u32; 8] = [
    0xce01_48d7,
    0xce21_48d7,
    0xce81_fcd7,
    0xce61_8cd7,
    0xce61_80d7,
    0xce61_84d7,
    0xcec0_80d7,
    0xce61_88d7,
];

fn initial() -> CpuState {
    let mut cpu = CpuState::default();
    cpu.pstate.el = 0;
    cpu.pstate.spsel = false;
    cpu.sys.cpacr_el1 = 3 << 20;
    cpu.sys.vbar_el1 = 0x1000;
    cpu.fpsr = 2;
    cpu.v[1] = 0x8000_0000_0000_0001_7fff_ffff_ffff_0000;
    cpu.v[6] = 0x5555_aaaa_ffff_0000_fedc_ba98_7654_3210;
    cpu.v[18] = 0xdead_beef_0bad_f00d_1122_3344_5566_7788;
    cpu.v[23] = u128::MAX;
    cpu
}

fn compare(cpu: &CpuState, words: &[u32], budget: u64, trap: Option<u64>) -> CpuState {
    let mut bus = Bus::new(16384);
    for (slot, word) in bus.ram.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        slot.copy_from_slice(&word.to_le_bytes());
    }
    for (slot, k) in bus.ram[0x2000..].as_chunks_mut::<8>().0.iter_mut().zip(K) {
        slot.copy_from_slice(&k.to_le_bytes());
    }
    let cfg = default_macos_config();
    let mut jit = Tier1JitEngine::with_arena(cfg, LeaseBus::from_bus(&bus), 0, 1 << 20).unwrap();
    let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, bus, 0).unwrap();
    vm.replace_state(cpu.clone()).unwrap();
    jit.replace_state(cpu.clone()).unwrap();
    let exit = vm.run(budget).unwrap();
    assert_eq!(exit, jit.run(budget).unwrap());
    assert_eq!(exit.reason, ExitReason::Budget);
    let state = vm.state();
    assert_eq!(state, jit.state());
    assert_eq!(state.fpsr, cpu.fpsr);
    if let Some(ec) = trap {
        assert_eq!(exit.retired, 0);
        assert_eq!(state.sys.esr_el1 >> 26, ec);
        assert_eq!(state.sys.elr_el1, 0);
        assert_eq!(state.pc, 0x1400);
        assert_eq!(state.v, cpu.v);
    } else {
        assert_eq!(exit.retired, budget);
        assert_eq!(state.pc, words.len() as u64 * 4);
    }
    state.clone()
}

fn check(cpu: &CpuState, word: u32, expected: u128) {
    let state = compare(cpu, &[word], 1, None);
    let mut vectors = cpu.v;
    vectors[(word & 31) as usize] = expected;
    assert_eq!(state.v, vectors, "{word:08x}");
    assert_eq!(state.x, cpu.x);
}

#[test]
fn sha3_apfs_site_and_aliases() {
    let mut cpu = initial();
    let (n, m, a) = (cpu.v[6], cpu.v[1], cpu.v[18]);
    let rotated_m = 0x0000_0000_0000_0003_ffff_ffff_fffe_0000;
    cpu.v[0] = m;
    check(&cpu, 0xce60_8c00, m ^ rotated_m); // RAX1 V0.2D, V0.2D, V0.2D
    for rd in [23, 6, 1, 18] {
        check(&cpu, (WORDS[0] & !31) | rd, n ^ m ^ a);
        check(&cpu, (WORDS[1] & !31) | rd, n ^ (m & !a));
    }
    for rd in [23, 6, 1] {
        check(&cpu, (WORDS[3] & !31) | rd, n ^ rotated_m);
        for shift in 0..64 {
            let x = n ^ m;
            let lo = (x as u64).rotate_left(64 - shift);
            let hi = ((x >> 64) as u64).rotate_left(64 - shift);
            let word = (WORDS[2] & !0xfc1f) | (shift << 10) | rd;
            check(&cpu, word, u128::from(lo) | (u128::from(hi) << 64));
        }
    }
}

#[test]
fn sha512_aliases_read_old_destination() {
    for &word in &WORDS[4..] {
        let mut cpu = initial();
        for rd in [6, 1] {
            if word == WORDS[6] && rd == 1 {
                continue; // SU0 has no Rm.
            }
            cpu.v[23] = cpu.v[rd];
            let expected = compare(&cpu, &[word], 1, None).v[23];
            check(&cpu, (word & !31) | rd as u32, expected);
        }
    }
}

#[test]
fn disabled_fp_and_undefined_words_trap_before_writeback() {
    let mut cpu = initial();
    for word in [
        0xce40_0000,
        0xce60_0c00,
        0xce60_cc00,
        0xcec1_8000,
        0xcec0_8800,
    ] {
        assert_eq!(decode(word), Err(DecodeFault::Undefined));
        compare(&cpu, &[word], 1, Some(0));
    }
    cpu.sys.cpacr_el1 = 0;
    for word in WORDS {
        compare(&cpu, &[word], 1, Some(7));
    }
}

#[test]
fn only_supported_ce_classes_decode() {
    // Exhaust bits 23:10 (including Rm, Ra and imm6) with Rn=Rd=31.
    for fields in 0..(1 << 14) {
        let word = 0xce00_03ff | (fields << 10);
        let op = fields >> 11;
        let sub = fields & 63;
        let allocated = match op {
            0 | 1 => sub < 32,
            3 => (32..36).contains(&sub),
            4 => true,
            6 => fields & 0x7ff == 32,
            _ => false,
        };
        let result = decode(word);
        if allocated {
            assert!(
                matches!(
                    result,
                    Ok(Instruction::MemExt(MemExt::IsaExt(IsaExt::VectorExt {
                        rd: 31,
                        rn: 31,
                        ..
                    })))
                ),
                "{word:08x}"
            );
        } else {
            assert_eq!(result, Err(DecodeFault::Undefined), "{word:08x}");
        }
    }
}

// D, N and M are register numbers, independent of lane size.
fn regs(base: u32, d: u32, n: u32, m: u32) -> u32 {
    base | d | (n << 5) | (m << 16)
}

fn sixteen_rounds(code: &mut Vec<u32>, expand: bool) {
    const ADD: u32 = 0x4ee0_8400; // ADD .2D
    const EXT: u32 = 0x6e00_4000; // EXT .16B, #8
    let mut state = [0, 1, 2, 3];
    for i in 0u32..8 {
        // V8..V15 hold a rolling 16-word message schedule, earlier word low.
        let w = |delta: u32| 8 + (i + delta) % 8;
        if expand {
            code.extend([
                regs(EXT, 5, w(4), w(5)),         // W[t-7], W[t-6]
                regs(0xcec0_8000, w(0), w(1), 0), // SU0
                regs(0xce60_8800, w(0), w(7), 5), // SU1
            ]);
        }
        let [ab, cd, ef, gh] = state;
        code.extend([
            0x3cc1_0404, // LDR Q4, [X0], #16
            regs(ADD, 4, 4, w(0)),
            regs(EXT, 4, 4, 4),   // reverse W+K for high-lane-first rounds
            regs(EXT, 5, ef, gh), // F,G
            regs(EXT, 6, cd, ef), // D,E
            regs(ADD, gh, gh, 4),
            regs(0xce60_8000, gh, 5, 6),   // H -> T1 pair
            regs(ADD, 7, cd, gh),          // new E,F
            regs(0xce60_8400, gh, cd, ab), // H2 -> new A,B
            regs(0x4ea0_1c00, cd, 7, 7),   // MOV
        ]);
        state.rotate_right(1);
    }
}

#[test]
fn fips_180_4_sha512_single_block_guest_loop() {
    // FIPS 180-4 sections 5.3.5 and 6.4.2. Only the IV, padded block,
    // K and loop count are inputs. The guest expands W and adds back the IV.
    let mut code = Vec::new();
    sixteen_rounds(&mut code, false);
    let loop_start = code.len();
    sixteen_rounds(&mut code, true);
    code.push(0xf100_0421); // SUBS X1, X1, #1
    let offset = loop_start as i32 - code.len() as i32;
    code.push(0x5400_0001 | ((offset as u32 & 0x7ffff) << 5)); // B.NE
    let loop_len = code.len() - loop_start;
    for i in 0..4 {
        code.push(regs(0x4ee0_8400, i, i, i + 16));
    }
    let budget = (code.len() + 3 * loop_len) as u64;
    for (first, length, expected) in [
        (
            0x6162_6380_0000_0000,
            24,
            [
                0xddaf35a193617aba,
                0xcc417349ae204131,
                0x12e6fa4e89a97ea2,
                0x0a9eeee64b55d39a,
                0x2192992a274fc1a8,
                0x36ba3c23a3feebbd,
                0x454d4423643ce80e,
                0x2a9ac94fa54ca49f,
            ],
        ),
        (
            0x8000_0000_0000_0000,
            0,
            [
                0xcf83e1357eefb8bd,
                0xf1542850d66d8007,
                0xd620e4050b5715dc,
                0x83f4a921d36ce9ce,
                0x47d0d13c5d85f2b0,
                0xff8318d2877eec2f,
                0x63b931bd47417a81,
                0xa538327af927da3e,
            ],
        ),
    ] {
        let mut cpu = initial();
        cpu.x[0] = 0x2000;
        cpu.x[1] = 4;
        cpu.v[..4].copy_from_slice(&[
            0xbb67ae8584caa73b_6a09e667f3bcc908,
            0xa54ff53a5f1d36f1_3c6ef372fe94f82b,
            0x9b05688c2b3e6c1f_510e527fade682d1,
            0x5be0cd19137e2179_1f83d9abfb41bd6b,
        ]);
        cpu.v.copy_within(..4, 16);
        cpu.v[8] = first;
        cpu.v[15] = length << 64;
        let state = compare(&cpu, &code, budget, None);
        assert_eq!(state.x[..2], [0x2000 + 80 * 8, 0]);
        let digest: [u64; 8] = std::array::from_fn(|i| (state.v[i / 2] >> (64 * (i % 2))) as u64);
        assert_eq!(digest, expected);
    }
}

// FIPS 180-4 section 4.2.3, in guest load order.
#[rustfmt::skip]
const K: [u64; 80] = [
    0x428a2f98d728ae22, 0x7137449123ef65cd, 0xb5c0fbcfec4d3b2f, 0xe9b5dba58189dbbc,
    0x3956c25bf348b538, 0x59f111f1b605d019, 0x923f82a4af194f9b, 0xab1c5ed5da6d8118,
    0xd807aa98a3030242, 0x12835b0145706fbe, 0x243185be4ee4b28c, 0x550c7dc3d5ffb4e2,
    0x72be5d74f27b896f, 0x80deb1fe3b1696b1, 0x9bdc06a725c71235, 0xc19bf174cf692694,
    0xe49b69c19ef14ad2, 0xefbe4786384f25e3, 0x0fc19dc68b8cd5b5, 0x240ca1cc77ac9c65,
    0x2de92c6f592b0275, 0x4a7484aa6ea6e483, 0x5cb0a9dcbd41fbd4, 0x76f988da831153b5,
    0x983e5152ee66dfab, 0xa831c66d2db43210, 0xb00327c898fb213f, 0xbf597fc7beef0ee4,
    0xc6e00bf33da88fc2, 0xd5a79147930aa725, 0x06ca6351e003826f, 0x142929670a0e6e70,
    0x27b70a8546d22ffc, 0x2e1b21385c26c926, 0x4d2c6dfc5ac42aed, 0x53380d139d95b3df,
    0x650a73548baf63de, 0x766a0abb3c77b2a8, 0x81c2c92e47edaee6, 0x92722c851482353b,
    0xa2bfe8a14cf10364, 0xa81a664bbc423001, 0xc24b8b70d0f89791, 0xc76c51a30654be30,
    0xd192e819d6ef5218, 0xd69906245565a910, 0xf40e35855771202a, 0x106aa07032bbd1b8,
    0x19a4c116b8d2d0c8, 0x1e376c085141ab53, 0x2748774cdf8eeb99, 0x34b0bcb5e19b48a8,
    0x391c0cb3c5c95a63, 0x4ed8aa4ae3418acb, 0x5b9cca4f7763e373, 0x682e6ff3d6b2b8a3,
    0x748f82ee5defb2fc, 0x78a5636f43172f60, 0x84c87814a1f0ab72, 0x8cc702081a6439ec,
    0x90befffa23631e28, 0xa4506cebde82bde9, 0xbef9a3f7b2c67915, 0xc67178f2e372532b,
    0xca273eceea26619c, 0xd186b8c721c0c207, 0xeada7dd6cde0eb1e, 0xf57d4f7fee6ed178,
    0x06f067aa72176fba, 0x0a637dc5a2c898a6, 0x113f9804bef90dae, 0x1b710b35131c471b,
    0x28db77f523047d84, 0x32caab7b40c72493, 0x3c9ebe0a15c9bebc, 0x431d67c49c100d4c,
    0x4cc5d4becb3e42b6, 0x597f299cfc657e2a, 0x5fcb6fab3ad6faec, 0x6c44198c4a475817,
];
