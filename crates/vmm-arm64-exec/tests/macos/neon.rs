#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
#![deny(unsafe_code)]

use crate::common::{Bus, LeaseBus};
use vmm_arm64_exec::jit::Tier1JitEngine;
use vmm_arm64_exec::{
    CpuState, DecodeFault, ExitReason, Interpreter, TranslationMode, decode, default_macos_config,
};

const Q: u32 = 1 << 30;
const U: u32 = 1 << 29;
const LOW: u128 = u64::MAX as u128;
const QC: u32 = 1 << 27;
const DATA: u128 = 0x8000_0000_7fff_ffff_ff80_0100_8102_00ff;
const DST: u128 = 0x1234_ffff_8765_0000_fedc_ba98_7654_3210;

fn initial() -> CpuState {
    let mut cpu = CpuState::default();
    cpu.pstate.el = 0;
    cpu.pstate.spsel = false;
    cpu.sys.cpacr_el1 = 3 << 20;
    cpu.sys.vbar_el1 = 0x1000;
    cpu.v.fill(DST);
    cpu.v[1] = DATA;
    cpu.v[2] = 0x7fff_8000_0000_0001_1010_8080_ffff_0001;
    cpu.x.fill(0x5555);
    cpu.fpsr = 2;
    cpu
}

fn compare(words: &[u32], cpu: &CpuState, exception: Option<u64>) -> CpuState {
    let mut bus = Bus::new(16384);
    for (slot, word) in bus.ram.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        slot.copy_from_slice(&word.to_le_bytes());
    }
    let cfg = default_macos_config();
    let mut jit = Tier1JitEngine::with_arena(cfg, LeaseBus::from_bus(&bus), 0, 65536).unwrap();
    let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, bus, 0).unwrap();
    vm.replace_state(cpu.clone()).unwrap();
    jit.replace_state(cpu.clone()).unwrap();
    let budget = words.len() as u64;
    let outcome = vm.run(budget).unwrap();
    assert_eq!(outcome, jit.run(budget).unwrap(), "{words:x?}");
    let state = vm.state();
    assert_eq!(state, jit.state(), "{words:x?}");
    assert_eq!(outcome.reason, ExitReason::Budget, "{words:x?}");
    assert_eq!(state.x, cpu.x);
    if let Some(ec) = exception {
        assert_eq!(outcome.retired, 0);
        assert_eq!(state.sys.esr_el1 >> 26, ec);
        assert_eq!(state.sys.elr_el1, 0);
        assert_eq!(state.pc, 0x1400);
        assert_eq!(state.v, cpu.v);
        assert_eq!(state.fpsr, cpu.fpsr);
    } else {
        assert_eq!(outcome.retired, budget);
        assert_eq!(state.pc, budget * 4);
    }
    state.clone()
}

fn check_flags(word: u32, cpu: &CpuState, expected: u128, flags: u32) {
    let state = compare(&[word], cpu, None);
    let mut v = cpu.v;
    v[(word & 31) as usize] = expected;
    assert_eq!(state.v, v, "{word:08x}");
    assert_eq!(state.fpsr, cpu.fpsr | flags, "{word:08x}");
}

fn check(word: u32, cpu: &CpuState, expected: u128) {
    check_flags(word, cpu, expected, 0);
}

fn mask(bits: u32) -> u128 {
    (1 << bits) - 1
}

fn packed(n: u32, bits: u32, f: impl Fn(u32) -> i128) -> u128 {
    (0..n).fold(0, |v, i| v | ((f(i) as u128 & mask(bits)) << (i * bits)))
}

fn read(v: u128, i: u32, bits: u32, signed: bool) -> i128 {
    let x = (v >> (i * bits)) & mask(bits);
    let bias = if signed { 1 << (bits - 1) } else { 0 };
    (x ^ bias) as i128 - bias as i128
}

#[test]
fn xnu_dfr0_and_random_seed_sites() {
    let mut cpu = initial();
    cpu.x[8] = 0x00f0_0000_0006;
    cpu.v[1] = 0xffff_fff4_ffff_ffec; // [-20, -12]
    let words = [
        0x0e04_0d00, // DUP V0.2S, W8
        0x2ea1_4400, // 0xfffffe000a09a410
        0x0f00_05e1,
        0x0e21_1c00,
        0x0f00_0421,
        0x0ea1_8400,
    ];
    assert_eq!(compare(&words, &cpu, None).v[0], 0x0000_0001_0000_0001);
    cpu.v[27] = 0x0001_0002_0003_0004_0005_0006_0007_0008;
    check(0x4e20_9b7b, &cpu, 0xff00_ff00_ff00_ff00_ff00_ff00_ff00_ff00);
    cpu.v[17] = (1 << 127) | 1;
    cpu.v[5] = (1 << 127) | 2;
    check(0x4ee5_8e39, &cpu, LOW << 64);
}

#[test]
fn register_shift_uses_signed_low_byte_even_when_rd_is_rm() {
    for size in 0..4 {
        let bits = 8 << size;
        for q in [0, Q] {
            if bits == 64 && q == 0 {
                continue;
            }
            let n = if q == 0 { 64 } else { 128 } / bits;
            let w = bits as i32;
            for shift in [-128, -w, 1 - w, -1, 0, 1, w - 1, w, 127] {
                let mut cpu = initial();
                cpu.v[2] = packed(n, bits, |i| 0x5500 | ((shift + i as i32) as u8 as i128));
                for (u, signed) in [(0, true), (U, false)] {
                    let expected = packed(n, bits, |i| {
                        let x = read(DATA, i, bits, signed);
                        let s = (shift + i as i32) as i8;
                        if s < 0 {
                            x >> s.unsigned_abs().min(127)
                        } else {
                            x << s
                        }
                    });
                    check(0x0e22_4422 | u | q | (size << 22), &cpu, expected);
                }
            }
        }
    }
}

#[test]
fn comparison_masks_and_modular_negation() {
    let cpu = initial();
    for size in 0..4 {
        let bits = 8 << size;
        for q in [0, Q] {
            if bits == 64 && q == 0 {
                continue;
            }
            let n = if q == 0 { 64 } else { 128 } / bits;
            for base in [
                0x0e20_9800,
                0x2e20_8800,
                0x0e20_8800,
                0x2e20_9800,
                0x0e20_a800,
                0x0e22_8c00,
                0x2e20_b800,
            ] {
                let expected = packed(n, bits, |i| {
                    let x = read(DATA, i, bits, true);
                    let pass = match base {
                        0x0e20_9800 => x == 0,
                        0x2e20_8800 => x >= 0,
                        0x0e20_8800 => x > 0,
                        0x2e20_9800 => x <= 0,
                        0x0e20_a800 => x < 0,
                        0x0e22_8c00 => x & read(cpu.v[2], i, bits, false) != 0,
                        _ => return -x,
                    };
                    -i128::from(pass)
                });
                check(base | q | (size << 22) | 0x21, &cpu, expected);
            }
        }
    }
}

#[test]
fn copy_indices_preserve_ins_neighbors_and_clear_scalar_high_bits() {
    let cpu = initial();
    check(0x6e08_0400, &cpu, DST);
    check(0x6e08_4420, &cpu, (DST & !LOW) | (DATA >> 64));
    check(0x6e18_0420, &cpu, (DST & LOW) | (DATA << 64));
    for size in 0..4 {
        let bits = 8 << size;
        let last = 128 / bits - 1;
        let imm5 = (2 * last + 1) << size;
        let x = DATA >> (128 - bits);
        check(0x5e00_0421 | (imm5 << 16), &cpu, x);
        for imm4 in 0..16 {
            let y = read(DATA, imm4 >> size, bits, false) as u128;
            let expected = (DATA & mask(128 - bits)) | (y << (128 - bits));
            check(0x6e00_0421 | (imm5 << 16) | (imm4 << 11), &cpu, expected);
        }
    }
}

#[test]
fn modified_immediates_cover_every_byte_position() {
    let cpu = initial();
    for (cmode, lane) in [
        (1, 0x0000_00a5),
        (3, 0x0000_a500),
        (5, 0x00a5_0000),
        (7, 0xa500_0000),
        (9, 0x00a5_00a5),
        (11, 0xa500_a500),
    ] {
        let imm = packed(4, 32, |_| lane);
        for q in [0, Q] {
            let keep = if q == 0 { LOW } else { u128::MAX };
            let w = 0x0f05_04a0 | (cmode << 12) | q;
            check(w, &cpu, (DST | imm) & keep);
            check(w | U, &cpu, DST & !imm & keep);
            assert!(decode(w | 0x800).is_err());
        }
    }
}

#[test]
fn long_sums_products_and_pairwise_extrema() {
    let cpu = initial();
    for size in 0..3 {
        let bits = 8 << size;
        let half = 64 / bits;
        let wide = bits * 2;
        for q in [0, Q] {
            let n = if q == 0 { half } else { half * 2 };
            let offset = n - half;
            for (u, signed) in [(0, true), (U, false)] {
                let op = (size << 22) | q | u | 0x20;
                let a = |i| read(DATA, i, bits, signed);
                let b = |i| read(cpu.v[2], i, bits, signed);
                let acc = |i| read(DST, i, wide, false);
                let pair = packed(n / 2, wide, |i| acc(i) + a(i * 2) + a(i * 2 + 1));
                check(0x0e20_6800 | op, &cpu, pair);
                if bits != 32 || q != 0 {
                    let sum = (0..n).map(a).sum::<i128>() as u128;
                    check(0x0e30_3800 | op, &cpu, sum & mask(wide));
                }
                let add = packed(half, wide, |i| a(offset + i) + b(offset + i));
                let addw = packed(half, wide, |i| read(DATA, i, wide, false) + b(offset + i));
                let mac = packed(half, wide, |i| acc(i) + a(offset + i) * b(offset + i));
                check(0x0e22_0000 | op, &cpu, add);
                check(0x0e22_1000 | op, &cpu, addw);
                check(0x0e22_8000 | op, &cpu, mac);
                for min in [false, true] {
                    let extrema = packed(n, bits, |i| {
                        let (x, y) = if i < n / 2 {
                            (a(2 * i), a(2 * i + 1))
                        } else {
                            (b(2 * i - n), b(2 * i - n + 1))
                        };
                        if min { x.min(y) } else { x.max(y) }
                    });
                    let base = if min { 0x0e22_ac00 } else { 0x0e22_a400 };
                    check(base | op, &cpu, extrema);
                }
            }
        }
    }
}

#[test]
fn saturating_narrow_reads_original_lanes_and_accumulates_qc() {
    for size in 0..3 {
        let bits = 8 << size;
        let n = 64 / bits;
        let limit = mask(bits) as i128;
        for q in [0, Q] {
            let word = 0x2e21_4821 | q | (size << 22);
            for delta in [0, 1] {
                let mut cpu = initial();
                cpu.v[1] = packed(n, 2 * bits, |i| limit + delta - i128::from(i));
                let half = packed(n, bits, |i| (limit + delta - i128::from(i)).min(limit));
                let result = if q == 0 {
                    half
                } else {
                    (half << 64) | (cpu.v[1] & LOW)
                };
                check_flags(word, &cpu, result, if delta == 0 { 0 } else { QC });
                cpu.fpsr |= QC;
                check(word, &cpu, result);
            }
        }
    }
}

#[test]
fn indexed_long_multiply_splits_m_between_lane_and_register() {
    let mut cpu = initial();
    cpu.v[18] = 0x5555_7777_3333_9999_6666_0000_0000_0005;
    let product = packed(2, 64, |i| read(DATA, i, 32, false) * 0x7654_3210);
    check(0x2f80_a020, &cpu, product);
    for q in [0, Q] {
        for size in [1, 2] {
            let bits = 8 << size;
            let n = 64 / bits;
            for hlm in 0..8 {
                let word = 0x2f02_a020 | q | (size << 22) | ((hlm & 4) << 9) | ((hlm & 3) << 20);
                let (reg, index) = if size == 1 {
                    (2, hlm)
                } else {
                    (2 + (hlm as usize % 2) * 16, hlm / 2)
                };
                let y = read(cpu.v[reg], index, bits, false);
                let expected = packed(n, bits * 2, |i| {
                    read(DATA, if q == 0 { i } else { i + n }, bits, false) * y
                });
                check(word, &cpu, expected);
            }
        }
    }
}

#[test]
fn scalar_simd_uses_vector_registers_and_softfloat_flags() {
    let mut cpu = initial();
    cpu.v[5] = u128::MAX;
    cpu.v[6] = 9;
    check(0x5ee6_84a5, &cpu, 8);
    for n in [0, 36, 63] {
        check(0x5f40_54a6 | (n << 16), &cpu, (LOW << n) & LOW);
    }
    cpu.v[2] = u128::MAX;
    check_flags(0x7e61_d842, &cpu, 0x43f0_0000_0000_0000, 16);
    cpu.v[7] = u128::MAX;
    check(0x5e21_d8e7, &cpu, 0xbf80_0000);
    check(0x5e61_d8e7, &cpu, 0xbff0_0000_0000_0000);
    cpu.v[6] = 0xc070_0000; // -3.75
    check_flags(0x5ea1_b8c7, &cpu, 0xffff_fffd, 16);
    cpu.v[6] = 0xc00e_0000_0000_0000;
    check_flags(0x5ee1_b8c7, &cpu, LOW - 2, 16);
    cpu.v[6] = 0x7ff8_0000_0000_0001;
    check_flags(0x5ee1_b8c7, &cpu, 0, 1);
    cpu.v[6] = 0xfff0_0000_0000_0000;
    check_flags(0x5ee1_b8c7, &cpu, 1 << 63, 1);
    cpu.v[6] = 1;
    cpu.fpcr = 1 << 24;
    check_flags(0x5ea1_b8c7, &cpu, 0, 128);
    cpu.v[2] = 16_777_217;
    check_flags(0x7e21_d842, &cpu, 0x4b80_0000, 16);
    cpu.fpcr = 1 << 22;
    check_flags(0x7e21_d842, &cpu, 0x4b80_0001, 16);
}

#[test]
fn undefined_widths_and_disabled_fp_trap_before_writeback() {
    let mut cpu = initial();
    let invalid = |word| {
        assert_eq!(decode(word), Err(DecodeFault::Undefined), "{word:08x}");
        compare(&[word], &cpu, Some(0));
    };
    for base in [
        0x2e20_4400,
        0x0e20_4400,
        0x0e20_9800,
        0x2e20_8800,
        0x0e20_8800,
        0x2e20_9800,
        0x0e20_a800,
        0x0e20_8c00,
        0x2e20_b800,
    ] {
        invalid(base | (3 << 22));
    }
    for q in [0, Q] {
        invalid(0x2f00_a000 | q);
        invalid(0x2fc0_a000 | q);
        invalid(0x2ee1_4800 | q);
        for u in [0, U] {
            for base in [
                0x0e20_6800,
                0x0e30_3800,
                0x0e20_1000,
                0x0e20_0000,
                0x0e20_8000,
                0x0e20_a400,
                0x0e20_ac00,
            ] {
                invalid(base | (3 << 22) | q | u);
            }
        }
    }
    for base in [0x6e00_0400, 0x5e00_0400] {
        invalid(base);
        invalid(base | (16 << 16));
    }
    invalid(0x0eb0_3800);
    invalid(0x2eb0_3800);
    cpu.sys.cpacr_el1 = 0;
    for word in [
        0x2ea1_4400,
        0x4e20_9b7b,
        0x6e08_0400,
        0x2e21_4821,
        0x7e61_d842,
    ] {
        compare(&[word], &cpu, Some(7));
    }
}
