#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
#![deny(unsafe_code)]

use crate::common::{Bus, LeaseBus};
use fyrun_arm64::*;
use fyrun_jit::*;

fn initial() -> CpuState {
    let mut s = CpuState::default();
    s.sys.cpacr_el1 = 3 << 20;
    s.sys.vbar_el1 = 0x1000;
    s.fpsr = 1 << 27;
    s.pstate.nzcv = 9;
    s.v = std::array::from_fn(|i| {
        0x8000_1234_5678_9abc_dead_beef_ffff_0001u128.wrapping_mul(i as u128 + 1)
    });
    s
}

fn compare(cpu: CpuState, code: &[u32], budget: u64, constants: &[u8]) -> CpuState {
    use fyrun_types::HostSimdCap;
    let mut bus = Bus::new(16384);
    for (slot, word) in bus.ram.as_chunks_mut::<4>().0.iter_mut().zip(code) {
        slot.copy_from_slice(&word.to_le_bytes());
    }
    bus.ram[0x2000..0x2000 + constants.len()].copy_from_slice(constants);
    let cfg = default_macos_config();
    let leases = [HostSimdCap::Sse2, HostSimdCap::Auto].map(|cap| (cap, LeaseBus::from_bus(&bus)));
    let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, bus, 0).unwrap();
    let trap = cpu.sys.cpacr_el1 == 0 || (cpu.pstate.el == 0 && cpu.sys.cpacr_el1 == 1 << 20);
    vm.replace_state(cpu.clone()).unwrap();
    let exit = vm.run(budget).unwrap();
    for (cap, lease) in leases {
        let mut jit = Tier1JitEngine::with_arena(cfg, lease, 0, 1 << 20).unwrap();
        jit.set_host_simd_cap(cap);
        jit.replace_state(cpu.clone()).unwrap();
        jit.set_exit_profiling(true);
        assert_eq!(exit, jit.run(budget).unwrap(), "{code:x?}");
        assert_eq!(vm.state(), jit.state(), "{code:x?}");
        let p = jit.exit_profile();
        let stats = jit.stats();
        assert_eq!(p.count(ExitReasonBucket::UnsupportedCrypto), 0);
        assert_eq!(p.total(), stats.slow_steps);
        assert_eq!(exit.retired, budget - u64::from(trap));
        if trap {
            assert_eq!(stats.slow_steps, 1);
            assert_eq!(p.count(ExitReasonBucket::FpFpenOrFpcrBail), 1);
            assert_eq!(stats.native_retired, budget - 1);
        } else if constants.is_empty() {
            assert_eq!(stats.native_retired, budget, "{code:x?}");
            assert_eq!(stats.slow_steps, 0);
        } else {
            assert_eq!(p.total(), p.count(ExitReasonBucket::MemFastMissVector));
        }
    }
    vm.state().clone()
}

fn regs(base: u32, d: u32, n: u32, m: u32) -> u32 {
    base | d | (n << 5) | (m << 16)
}

#[test]
fn all_crypto_shapes_and_aliases() {
    let unary = [
        0x4e28_4800,
        0x4e28_5800,
        0x4e28_6800,
        0x4e28_7800,
        0x5e28_0800,
        0x5e28_1800,
        0x5e28_2800,
        0xcec0_8000,
    ];
    let binary = [
        0x0e20_e000,
        0x4e20_e000,
        0x0ee0_e000,
        0x4ee0_e000,
        0x5e00_0000,
        0x5e00_1000,
        0x5e00_2000,
        0x5e00_3000,
        0x5e00_4000,
        0x5e00_5000,
        0x5e00_6000,
        0xce60_8000,
        0xce60_8400,
        0xce60_8800,
        0xce60_8c00,
        0xce00_4800,
        0xce20_4800,
        0xce80_0000,
        0xce80_fc00,
    ];
    for base in unary.into_iter().chain(binary) {
        for (d, n, m) in [
            (31, 16, 29),
            (16, 16, 29),
            (29, 16, 29),
            (31, 16, 16),
            (31, 31, 31),
            (18, 16, 29),
        ] {
            let word = regs(base, d, n, if unary.contains(&base) { 0 } else { m });
            let out = compare(initial(), &[word], 1, &[]);
            assert_eq!(out.pc, 4);
        }
    }
}

const SITES: [u32; 3] = [0x5e02_4020, 0x4e28_4820, 0xce02_0c20];

#[test]
fn cmp_crypto_csel_and_branch() {
    for word in SITES {
        for x in [0, 1] {
            let mut cpu = initial();
            cpu.x[..3].copy_from_slice(&[x, 13, 27]);
            let cmp = 0xf100_001f; // CMP X0,#0
            let branch = compare(cpu.clone(), &[cmp, word, 0x5400_0040], 3, &[]);
            assert_eq!(branch.pc, if x == 0 { 16 } else { 12 });
            let select = compare(cpu, &[cmp, word, 0x9a82_0023], 3, &[]);
            assert_eq!(select.x[3], if x == 0 { 13 } else { 27 });
        }
    }
}

#[test]
fn fpen_fault_preserves_cmp_and_vectors() {
    for word in SITES {
        for (el, fpen) in [(1, 0), (0, 1)] {
            let mut cpu = initial();
            cpu.pstate.el = el;
            cpu.pstate.spsel = el == 1;
            cpu.sys.cpacr_el1 = fpen << 20;
            let out = compare(cpu.clone(), &[0xf100_001f, word], 2, &[]);
            assert_eq!(out.sys.esr_el1 >> 26, 7);
            assert_eq!(out.sys.elr_el1, 4);
            assert_eq!(out.sys.spsr_el1 >> 28, 6);
            assert_eq!(out.v, cpu.v);
        }
    }
}

#[test]
fn sha256_64_round_loop() {
    let mut cpu = initial();
    cpu.x[0] = 16;
    let code = [
        0x4ea0_1c03, // MOV V3.16B,V0.16B
        0x5e02_4020,
        0x5e02_5061,
        0x5e28_28a2,
        0x5e07_60c2,
        0xf100_0400,
        0x54ff_ff41, // SUBS X0,X0,#1 / B.NE -24
    ];
    let out = compare(cpu, &code, 112, &[]);
    assert_eq!(out.x[0], 0);
    assert_eq!(out.pc, 28);
}

fn sha256_block() -> Vec<u32> {
    let mut code = vec![];
    for i in 0u32..16 {
        let w = |delta: u32| 8 + (i + delta) % 4;
        if i >= 4 {
            code.extend([
                regs(0x5e28_2800, w(0), w(1), 0),
                regs(0x5e00_6000, w(0), w(2), w(3)),
            ]);
        }
        code.extend([
            0x3cc1_0404, // LDR Q4,[X0],#16
            regs(0x4ea0_8400, 2, 4, w(0)),
            0x4ea0_1c03,
            0x5e02_4020,
            0x5e02_5061,
        ]);
    }
    for i in 0..2 {
        code.push(regs(0x4ea0_8400, i, i, i + 16));
    }
    code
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

// FIPS 180-4 sections 4.2, 5 and 6. SHA-256 uses the high halves of the first 64 K and IV words.
#[test]
fn multiblock_sha256_and_sha512() {
    let iv = [
        0x6a09e667f3bcc908u64,
        0xbb67ae8584caa73b,
        0x3c6ef372fe94f82b,
        0xa54ff53a5f1d36f1,
        0x510e527fade682d1,
        0x9b05688c2b3e6c1f,
        0x1f83d9abfb41bd6b,
        0x5be0cd19137e2179,
    ];
    for (bytes, input, expected) in [
        (
            4,
            b"abc".as_slice(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        ),
        (
            4,
            b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq",
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
        ),
        (
            4,
            &[b'a'; 128],
            "6836cf13bac400e9105071cd6af47084dfacad4e5e302c94bfed24e013afb73e",
        ),
        (
            8,
            &[b'a'; 128],
            "b73d1929aa615934e61a871596b3f3b33359f42b8175602e89f7e06e5f658a243667807ed300314b95cacdd579f3e33abdfbe351909519a846d465c59582f321",
        ),
    ] {
        let (code, constants) = if bytes == 4 {
            let k = K[..64]
                .iter()
                .flat_map(|x| ((*x >> 32) as u32).to_le_bytes())
                .collect::<Vec<_>>();
            (sha256_block(), k)
        } else {
            let mut code = Vec::new();
            for i in 0..5 {
                sixteen_rounds(&mut code, i != 0);
            }
            for i in 0..4 {
                code.push(regs(0x4ee0_8400, i, i, i + 16));
            }
            (code, K.iter().flat_map(|x| x.to_le_bytes()).collect())
        };
        let mut cpu = initial();
        let lanes = 16 / bytes;
        let count = 8 / lanes;
        cpu.v[..count].fill(0);
        for (i, x) in iv.into_iter().enumerate() {
            cpu.v[i / lanes] |= u128::from(x >> (64 - 8 * bytes)) << (8 * bytes * (i % lanes));
        }
        let mut message = input.to_vec();
        message.push(0x80);
        let end = (message.len() + 2 * bytes).next_multiple_of(16 * bytes);
        message.resize(end, 0);
        message[end - 8..].copy_from_slice(&(8 * input.len() as u64).to_be_bytes());
        for block in message.chunks_exact(16 * bytes) {
            cpu.pc = 0;
            cpu.x[0] = 0x2000;
            cpu.v.copy_within(..count, 16);
            for (i, mut v) in block.as_chunks::<16>().0.iter().copied().enumerate() {
                for lane in v.chunks_exact_mut(bytes) {
                    lane.reverse();
                }
                cpu.v[8 + i] = u128::from_le_bytes(v);
            }
            cpu = compare(cpu, &code, code.len() as u64, &constants);
            assert_eq!(cpu.x[0], 0x2000 + constants.len() as u64);
        }
        let mut digest = String::new();
        for v in &cpu.v[..count] {
            for lane in v.to_le_bytes().chunks_exact(bytes) {
                for byte in lane.iter().rev() {
                    use std::fmt::Write;
                    write!(digest, "{byte:02x}").unwrap();
                }
            }
        }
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
