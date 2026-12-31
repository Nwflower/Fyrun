#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
#![deny(unsafe_code)]

use crate::common::{Bus, LeaseBus};
use vmm_arm64_exec::jit::Tier1JitEngine;
use vmm_arm64_exec::{
    CpuState, DecodeFault, ExitReason, Interpreter, TranslationMode, decode, default_macos_config,
};

enum Effect {
    Vector(u128),
    Zero,
    Trap(u64),
}

fn initial(el: u8) -> CpuState {
    let mut cpu = CpuState::default();
    cpu.pstate.el = el;
    cpu.pstate.spsel = el == 1;
    cpu.sys.cpacr_el1 = 3 << 20;
    cpu.sys.vbar_el1 = 0x1000;
    cpu.fpsr = 2;
    cpu.v = std::array::from_fn(|i| u128::MAX - i as u128);
    cpu.x.fill(u64::MAX);
    cpu
}

fn check(cpu: &CpuState, word: u32, effect: Effect) {
    let mut bus = Bus::new(16384);
    bus.ram[..4].copy_from_slice(&word.to_le_bytes());
    let cfg = default_macos_config();
    let mut jit = Tier1JitEngine::with_arena(cfg, LeaseBus::from_bus(&bus), 0, 1 << 20).unwrap();
    let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, bus, 0).unwrap();
    vm.replace_state(cpu.clone()).unwrap();
    jit.replace_state(cpu.clone()).unwrap();
    let exit = vm.run(1).unwrap();
    assert_eq!(exit, jit.run(1).unwrap());
    assert_eq!(exit.reason, ExitReason::Budget, "{word:08x}");
    let state = vm.state();
    assert_eq!(state, jit.state(), "{word:08x}");
    assert_eq!(state.fpsr, cpu.fpsr);
    let (mut v, mut x) = (cpu.v, cpu.x);
    let rd = (word & 31) as usize;
    match effect {
        Effect::Vector(value) => v[rd] = value,
        Effect::Zero => {
            if rd != 31 {
                x[rd] = 0;
            }
        }
        Effect::Trap(ec) => {
            assert_eq!(state.sys.esr_el1 >> 26, ec);
            if ec == 0 {
                assert_eq!(state.sys.esr_el1, 0x0200_0000, "{word:08x}");
            }
            assert_eq!(state.sys.elr_el1, 0);
            assert_eq!(state.pc, if cpu.pstate.el == 0 { 0x1400 } else { 0x1200 });
        }
    }
    if matches!(effect, Effect::Trap(_)) {
        assert_eq!(exit.retired, 0);
    } else {
        assert_eq!(exit.retired, 1);
        assert_eq!(state.pc, 4);
    }
    assert_eq!(state.v, v, "{word:08x}");
    assert_eq!(state.x, x, "{word:08x}");
}

fn pair(lane: u64) -> u128 {
    u128::from(lane) * ((1 << 64) + 1)
}

#[test]
fn all_fmov_immediates() {
    let cpu = initial(0);
    for i in 0u32..256 {
        let field = ((i >> 5) << 16) | ((i & 31) << 5);
        let exponent = [1, 2, 3, 4, -3, -2, -1, 0][(i >> 4 & 7) as usize];
        let n = f64::from(16 + (i & 15)) * if i < 128 { 1.0 } else { -1.0 };
        let value = n * 2f64.powi(exponent - 4);
        let singles = u64::from((value as f32).to_bits()) * 0x1_0000_0001;
        check(&cpu, 0x0f00_f400 | field, Effect::Vector(singles.into()));
        check(&cpu, 0x4f00_f400 | field, Effect::Vector(pair(singles)));
        check(
            &cpu,
            0x6f00_f41f | field,
            Effect::Vector(pair(value.to_bits())),
        );
        assert_eq!(decode(0x2f00_f400 | field), Err(DecodeFault::Undefined));
    }
    check(&cpu, 0x6f07_f600, Effect::Vector(pair((-1f64).to_bits())));
}

#[test]
fn access_and_reserved_encodings() {
    for el in [0, 1] {
        let mut cpu = initial(el);
        for word in [0x6f07_fe00, 0x2f07_fe00, 0x4f00_ec00, 0x2f07_f600] {
            assert_eq!(decode(word), Err(DecodeFault::Undefined), "{word:08x}");
            check(&cpu, word, Effect::Trap(0));
        }
        cpu.sys.cpacr_el1 = 0;
        for word in [0x0f07_f600, 0x4f07_f600, 0x6f07_f600, 0x6f07_e600] {
            check(&cpu, word, Effect::Trap(7));
        }
    }
}

#[test]
fn o2_one_preserves_only_fp16_fmov() {
    for q in [0, 1] {
        for op in [0, 1] {
            for mode in 0..16 {
                let word = 0x0f00_0c00 | (q << 30) | (op << 29) | (mode << 12);
                let is_fp16_fmov = op == 0 && mode == 15;
                for hi in 0..8 {
                    for lo in 0..1024 {
                        let encoding = word | (hi << 16) | lo;
                        if is_fp16_fmov {
                            assert!(decode(encoding).is_ok(), "{encoding:08x}");
                        } else {
                            assert_eq!(
                                decode(encoding),
                                Err(DecodeFault::Undefined),
                                "{encoding:08x}"
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn integer_siblings() {
    let mut cpu = initial(0);
    cpu.v[0] = pair(0x5555_5555_5555_5555);
    for q in [false, true] {
        for op in [false, true] {
            for mode in 0..15u32 {
                let word = 0x0f05_04a0 | (u32::from(q) << 30) | (u32::from(op) << 29) | mode << 12;
                let lane = match mode {
                    0..=7 => 0x0000_00a5_0000_00a5u64 << (8 * (mode / 2)),
                    8..=11 => 0x00a5_00a5_00a5_00a5 << (8 * ((mode - 8) / 2)),
                    12 => 0x0000_a5ff_0000_a5ff,
                    13 => 0x00a5_ffff_00a5_ffff,
                    _ if op => 0xff00_ff00_00ff_00ff,
                    _ => 0xa5a5_a5a5_a5a5_a5a5,
                };
                let mask = if op && mode < 14 { !lane } else { lane };
                let result = match (mode < 12 && mode % 2 == 1, op) {
                    (true, true) => cpu.v[0] as u64 & mask,
                    (true, false) => cpu.v[0] as u64 | mask,
                    _ => mask,
                };
                check(
                    &cpu,
                    word,
                    Effect::Vector(if q { pair(result) } else { result.into() }),
                );
            }
        }
    }
}

#[test]
fn xnu_error_dump_reads_are_el1_only() {
    for word in [
        0xd53e_f008,
        0xd53b_f809,
        0xd53b_f90a,
        0xd53b_fa0b,
        0xd53b_f00c,
        0xd53c_f00d,
    ] {
        check(&initial(1), word, Effect::Zero);
        check(&initial(1), word | 31, Effect::Zero);
        check(&initial(0), word, Effect::Trap(0));
        for el in [0, 1] {
            check(&initial(el), word & !(1 << 21), Effect::Trap(0));
        }
    }
}
