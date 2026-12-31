#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
#![deny(unsafe_code)]

use crate::common::{Bus, LeaseBus};
use vmm_arm64_exec::jit::Tier1JitEngine;
use vmm_arm64_exec::{
    CpuState, ExitReason, Instruction, Interpreter, IsaExt, MemExt, TranslationMode, decode,
    default_macos_config,
};

// LLVM MC 23.1.6: word, unsigned, destination lanes, broadcast group.
const CASES: [(u32, bool, usize, Option<usize>); 8] = [
    (0x0e82_9461, false, 2, None),
    (0x2e82_9461, true, 2, None),
    (0x4e82_9461, false, 4, None),
    (0x6e82_9461, true, 4, None),
    (0x0f92_e061, false, 2, Some(0)),
    (0x2fb2_e061, true, 2, Some(1)),
    (0x4f92_e861, false, 4, Some(2)),
    (0x6fb2_e861, true, 4, Some(3)),
];

fn initial() -> CpuState {
    let mut cpu = CpuState::default();
    cpu.pstate.el = 0;
    cpu.pstate.spsel = false;
    cpu.sys.cpacr_el1 = 3 << 20;
    cpu.sys.vbar_el1 = 0x1000;
    cpu.fpsr = 2;
    cpu.v[1] = 0x8000_0000_1234_5678_0000_0001_ffff_ffff;
    cpu.v[3] = 0x80ff_0102_7f80_0034_8080_8080_8080_8080;
    cpu.v[2] = 0x8001_fe03_0706_0504_7f7f_7f7f_8080_8080;
    cpu.v[18] = 0xff00_0080_0080_0001_0000_ffff_1234_5678;
    cpu
}

fn check(cpu: &CpuState, word: u32, expected: Option<u128>) {
    let mut bus = Bus::new(16384);
    bus.ram[..4].copy_from_slice(&word.to_le_bytes());
    let cfg = default_macos_config();
    let mut jit = Tier1JitEngine::with_arena(cfg, LeaseBus::from_bus(&bus), 0, 1 << 20).unwrap();
    let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, bus, 0).unwrap();
    vm.replace_state(cpu.clone()).unwrap();
    jit.replace_state(cpu.clone()).unwrap();
    let exit = vm.run(1).unwrap();
    assert_eq!(exit, jit.run(1).unwrap());
    assert_eq!(exit.reason, ExitReason::Budget);
    let state = vm.state();
    assert_eq!(state, jit.state());
    assert_eq!(state.fpsr, cpu.fpsr);
    let mut vectors = cpu.v;
    if let Some(value) = expected {
        assert_eq!(exit.retired, 1);
        assert_eq!(state.pc, 4);
        vectors[(word & 31) as usize] = value;
    } else {
        assert_eq!(exit.retired, 0);
        assert_eq!(state.sys.esr_el1 >> 26, 7);
        assert_eq!(state.sys.elr_el1, 0);
        assert_eq!(state.pc, 0x1400);
    }
    assert_eq!(state.v, vectors, "{word:08x}");
}

#[test]
fn llvm_words_and_byte_reference() {
    let cpu = initial();
    for (word, unsigned, lanes, index) in CASES {
        let m = if index.is_some() { 18 } else { 2 };
        assert!(matches!(decode(word),
            Ok(Instruction::MemExt(MemExt::IsaExt(IsaExt::VectorExt {
                rd: 1, rn: 3, rm, ..
            }))) if usize::from(rm) == m
        ));
        let byte = |r: usize, i: usize| {
            let x = i64::from(cpu.v[r].to_le_bytes()[i]);
            if unsigned || x < 128 { x } else { x - 256 }
        };
        let mut expected = 0u128;
        for e in 0..lanes {
            let mut sum = i64::from((cpu.v[1] >> (32 * e)) as u32);
            for i in 0..4 {
                sum += byte(3, 4 * e + i) * byte(m, 4 * index.unwrap_or(e) + i);
            }
            expected |= u128::from(sum as u32) << (32 * e);
        }
        check(&cpu, word, Some(expected));
    }
}

#[test]
fn extremes_wrap_per_lane_and_clear_upper_half() {
    let mut cpu = initial();
    check(&cpu, 0x0e82_9461, Some(0xffff_0201_0000_ffff));
    cpu.v[2] = u128::MAX;
    cpu.v[3] = u128::MAX;
    check(&cpu, 0x2e82_9461, Some(0x0003_f805_0003_f803));
}

#[test]
fn aliases_use_original_groups() {
    let mut cpu = initial();
    cpu.v[31] = 0x0404_0404_0303_0303_0202_0202_0101_0101;
    check(
        &cpu,
        0x6e9f_97ff,
        Some(0x0404_0444_0303_0327_0202_0212_0101_0105),
    );
    // Broadcast group zero even after lane zero changes.
    check(
        &cpu,
        0x4f9f_e3ff,
        Some(0x0404_0414_0303_030f_0202_020a_0101_0105),
    );
    // Q=0 still reads group three before clearing the upper half.
    check(&cpu, 0x2fbf_ebff, Some(0x0202_0222_0101_0111));
}

#[test]
fn wrong_sizes_and_reserved_bits() {
    for (word, _, _, _) in CASES {
        for flip in [1 << 22, 2 << 22, 3 << 22, 1 << 10] {
            assert!(decode(word ^ flip).is_err(), "{:08x}", word ^ flip);
        }
    }
}

#[test]
fn fpen_traps_before_writeback() {
    let mut cpu = initial();
    cpu.sys.cpacr_el1 = 0;
    for (word, _, _, _) in CASES {
        check(&cpu, word, None);
    }
}
