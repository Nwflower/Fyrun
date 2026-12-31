#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
#![deny(unsafe_code)]

use crate::common::{Bus, LeaseBus};
use vmm_arm64_exec::jit::Tier1JitEngine;
use vmm_arm64_exec::{
    CpuState, DecodeFault, ExitReason, Instruction, Interpreter, TranslationMode, VectorOp, decode,
    default_macos_config,
};

const Q: u32 = 1 << 30;
const U: u32 = 1 << 29;
const SRC: u128 = 0x7fff_ffff_ffff_00ad_81fe_7f03_80aa_0155;
const DST: u128 = 0x3567_89ab_cdef_1234_5678_9abc_def0_1234;

fn initial() -> CpuState {
    let mut cpu = CpuState::default();
    cpu.pstate.el = 0;
    cpu.pstate.spsel = false;
    cpu.sys.cpacr_el1 = 3 << 20;
    cpu.sys.vbar_el1 = 0x1000;
    cpu.fpsr = 0x11;
    cpu.v.fill(DST);
    cpu.v[31] = SRC;
    cpu
}

fn compare(words: &[u32], cpu: CpuState) -> CpuState {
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
    assert_eq!(vm.state(), jit.state(), "{words:x?}");
    assert_eq!(outcome.reason, ExitReason::Budget, "{words:x?}");
    assert_eq!(vm.state().fpsr, cpu.fpsr);
    if cpu.sys.cpacr_el1 == 0 {
        assert_eq!(outcome.retired, 0);
        assert_eq!(vm.state().sys.esr_el1 >> 26, 7);
        assert_eq!(vm.state().sys.elr_el1, 0);
        assert_eq!(vm.state().pc, 0x1400);
        assert_eq!(vm.state().v, cpu.v);
    } else {
        assert_eq!(outcome.retired, budget);
        assert_eq!(jit.stats().native_retired, budget);
        assert_eq!(vm.state().pc, 4 * budget);
    }
    vm.state().clone()
}

#[test]
fn alpine_sxtl_in_place_selects_the_original_half() {
    let word = 0x0f20_a7ff;
    assert!(matches!(
        decode(word),
        Ok(Instruction::Vector {
            op: VectorOp::Sshll {
                bits: 32,
                shift: 0,
                q: false
            },
            rd: 31,
            rn: 31,
            ..
        })
    ));
    let mut cpu = initial();
    cpu.v[31] = 0x7fff_ffff_8000_0000_ffff_ffd6_0000_002a;
    assert_eq!(
        compare(&[word], cpu.clone()).v[31],
        0xffff_ffff_ffff_ffd6_0000_0000_0000_002a
    );
    let extremes = 0x0000_0000_7fff_ffff_ffff_ffff_8000_0000;
    assert_eq!(compare(&[word | Q], cpu.clone()).v[31], extremes);
    cpu.v[31] = cpu.v[31].rotate_left(64);
    assert_eq!(compare(&[word], cpu).v[31], extremes);
}

#[test]
fn sxtl_between_native_shifts_observes_in_block_writes() {
    let mut cpu = initial();
    cpu.v[31] = 0x4000_0000_ffff_ffff;
    let words = [
        0x4f21_57ff, // SHL V31.4S, V31.4S, #1
        0x0f20_a7ff, // SXTL V31.2D, V31.2S
        0x4f7f_07e1, // SSHR V1.2D, V31.2D, #1
    ];
    let result = compare(&words, cpu);
    assert_eq!(result.v[31], 0xffff_ffff_8000_0000_ffff_ffff_ffff_fffe);
    assert_eq!(result.v[1], 0xffff_ffff_c000_0000_ffff_ffff_ffff_ffff);
}

// Each instruction reads V31 and has a separate, prefilled destination.
fn check_lanes(cases: &[(u32, u128)]) {
    let words: Vec<_> = cases
        .iter()
        .enumerate()
        .map(|(rd, &(base, _))| base | (31 << 5) | rd as u32)
        .collect();
    let cpu = compare(&words, initial());
    for (i, &(_, expected)) in cases.iter().enumerate() {
        assert_eq!(cpu.v[i], expected, "word={:08x}", words[i]);
    }
    assert_eq!(cpu.v[31], SRC);
}

fn pack(count: u32, bits: u32, lane: impl Fn(u32) -> u128) -> u128 {
    let mask = (1u128 << bits) - 1;
    (0..count).fold(0, |out, i| out | ((lane(i) & mask) << (i * bits)))
}

fn signed(value: u128, bits: u32) -> i128 {
    let sign = 1u128 << (bits - 1);
    (value ^ sign) as i128 - sign as i128
}

#[test]
fn widening_all_shifts_including_extensions_and_fixed_shll() {
    for size in 0..3 {
        let bits = 8 << size;
        for q in [0, Q] {
            let half = if q == 0 {
                SRC as u64
            } else {
                (SRC >> 64) as u64
            };
            let lane = |i| u128::from(half >> (i * bits)) & ((1u128 << bits) - 1);
            for shift in 0..bits {
                let base = 0x0f00_a400 | q | ((bits + shift) << 16);
                let sx = pack(64 / bits, bits * 2, |i| {
                    (signed(lane(i), bits) << shift) as u128
                });
                let ux = pack(64 / bits, bits * 2, |i| lane(i) << shift);
                check_lanes(&[(base, sx), (base | U, ux)]);
            }
            let shll = 0x2e21_3800 | q | (size << 22);
            let expected = pack(64 / bits, bits * 2, |i| lane(i) << bits);
            check_lanes(&[(shll, expected)]);
        }
    }
}

#[test]
fn narrowing_all_shifts_preserve_only_the_required_half() {
    for bits in [8, 16, 32] {
        for shift in 1..=bits {
            let base = 0x0f00_8400 | ((2 * bits - shift) << 16);
            let half = |round: bool| {
                pack(64 / bits, bits, |i| {
                    let lane = (SRC >> (2 * bits * i)) & ((1u128 << (2 * bits)) - 1);
                    let carry = (lane >> (shift - 1)) & 1;
                    (lane >> shift) + if round { carry } else { 0 }
                })
            };
            let high = |value| (value << 64) | u128::from(DST as u64);
            check_lanes(&[
                (base, half(false)),
                (base | Q, high(half(false))),
                (base | 0x800, half(true)),
                (base | Q | 0x800, high(half(true))),
            ]);
        }
    }
}

#[test]
fn rshrn2_rounds_through_bit_64_and_preserves_aliased_low_half() {
    let mut cpu = initial();
    cpu.v[0] = 0xffff_ffff_ffff_ffff_0000_0001_8000_0000;
    // RSHRN2 V0.4S, V0.2D, #32. The high input rounds to 2^32, truncated to zero.
    assert_eq!(
        compare(&[0x4f20_8c00], cpu).v[0],
        0x0000_0000_0000_0002_0000_0001_8000_0000
    );
}

#[test]
fn same_width_all_arrangements_and_immediates() {
    for bits in [8, 16, 32, 64] {
        for q in [0, Q] {
            if bits == 64 && q == 0 {
                continue;
            }
            let count = if q == 0 { 64 } else { 128 } / bits;
            let mask = (1u128 << bits) - 1;
            for left in 0..bits {
                let right = bits - left;
                let base = 0x0f00_0400 | q | ((bits + left) << 16);
                let lanes = |f: &dyn Fn(u128, u128) -> u128| {
                    pack(count, bits, |i| {
                        f((SRC >> (i * bits)) & mask, (DST >> (i * bits)) & mask)
                    })
                };
                let carry = |v: u128| (v >> (right - 1)) & 1;
                let keep = (1u128 << left) - 1;
                check_lanes(&[
                    (base, lanes(&|v, _| (signed(v, bits) >> right) as u128)),
                    (base | U, lanes(&|v, _| v >> right)),
                    (
                        base | 0x2000,
                        lanes(&|v, _| ((signed(v, bits) >> right) + carry(v) as i128) as u128),
                    ),
                    (base | U | 0x2000, lanes(&|v, _| (v >> right) + carry(v))),
                    (base | U | 0x4000, lanes(&|v, d| (v >> right) | (d & !keep))),
                    (base | 0x5000, lanes(&|v, _| v << left)),
                    (base | U | 0x5000, lanes(&|v, d| (v << left) | (d & keep))),
                ]);
            }
        }
    }
}

#[test]
fn fpen_zero_traps_before_writeback() {
    for word in [
        0x0f20_a7ff,
        0x6f1f_a420,
        0x0f08_8420,
        0x4f3f_8c20,
        0x2e21_3800,
        0x4f40_2420,
        0x2f3f_2420,
        0x2f10_4420,
        0x6f0f_5420,
    ] {
        let mut cpu = initial();
        cpu.sys.cpacr_el1 = 0;
        compare(&[word], cpu);
    }
}

#[test]
fn reserved_widths_and_modified_immediates_do_not_alias_shifts() {
    for q in [0, Q] {
        assert_eq!(decode(0x2ee1_3800 | q), Err(DecodeFault::Undefined));
        for base in [0x0f00_a400, 0x2f00_a400, 0x0f00_8400, 0x0f00_8c00] {
            for imm in 64..128 {
                assert_eq!(decode(base | q | (imm << 16)), Err(DecodeFault::Undefined));
            }
            for immb in 0..8 {
                assert!(matches!(
                    decode(base | q | (immb << 16)),
                    Ok(Instruction::Vector {
                        op: VectorOp::Movi(_),
                        ..
                    }) | Err(_)
                ));
            }
        }
    }
    for base in [
        0x0f40_0400,
        0x2f40_0400,
        0x0f40_2400,
        0x2f40_2400,
        0x2f40_4400,
        0x0f40_5400,
        0x2f40_5400,
    ] {
        assert_eq!(decode(base), Err(DecodeFault::Undefined));
    }
    // U=1 in the narrow class encodes saturating SQSHRUN/SQRSHRUN.
    for word in [0x2f08_8420, 0x6f08_8c20] {
        assert!(
            decode(word).is_ok(),
            "SQSHRUN/SQRSHRUN {word:#010x} must decode"
        );
    }
}
