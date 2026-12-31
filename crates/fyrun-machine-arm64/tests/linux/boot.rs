//! Offline EL1 regression cases derived from Alpine 3.22's ARM64 boot path.
#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
#![deny(unsafe_code)]

use crate::common::{Bus, LeaseBus};
use fyrun_arm64::*;
use fyrun_jit::Tier1JitEngine;
use fyrun_machine_arm64::platform::RAM_BASE;
use fyrun_machine_arm64::{Arm64Machine, Arm64MachineConfig, Arm64SmpRunner, SmpEngineKind};
use fyrun_types::{Gpa, GuestMemory};

fn compare(words: &[u32], cpu: CpuState, mut bus: Bus, retired: u64, exit: ExitReason) -> CpuState {
    for (dst, word) in bus.ram.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        dst.copy_from_slice(&word.to_le_bytes());
    }
    let cfg = Arm64ExecConfig {
        pauth_policy: PauthPolicy::FullQarma5,
        ..default_macos_config()
    };
    let mut jit = Tier1JitEngine::with_arena(cfg, LeaseBus::from_bus(&bus), 0, 65536).unwrap();
    let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, bus, 0).unwrap();
    vm.replace_state(cpu.clone()).unwrap();
    jit.replace_state(cpu).unwrap();
    let steps = words.len() as u64;
    let expected = RunOutcome {
        steps,
        retired,
        reason: exit,
    };
    assert_eq!(vm.run(steps).unwrap(), expected, "{words:x?}");
    assert_eq!(jit.run(steps).unwrap(), expected, "{words:x?}");
    assert_eq!(vm.state(), jit.state(), "{words:x?}");
    assert!(vm.platform().ram == jit.platform().to_bytes());
    vm.state().clone()
}

fn run(words: &[u32], cpu: CpuState) -> CpuState {
    compare(
        words,
        cpu,
        Bus::new(4096),
        words.len() as u64,
        ExitReason::Budget,
    )
}

fn trap(word: u32, cpu: CpuState, ec: u64) -> CpuState {
    let result = compare(&[word], cpu, Bus::new(4096), 0, ExitReason::Budget);
    assert_eq!(result.sys.esr_el1 >> 26, ec, "{word:x}");
    assert_eq!(result.sys.elr_el1, 0);
    result
}

fn hint(n: u32) -> u32 {
    0xd503_201f | (n << 5)
}

fn signed_cpu() -> CpuState {
    let mut cpu = CpuState {
        sp_el1: 0x8120,
        ..Default::default()
    };
    cpu.sys.sctlr_el1 = 3 << 30;
    cpu.sys.tcr_el1 = 16;
    cpu.keys.ia = 0x1234;
    cpu.keys.ib = 0xabcd;
    cpu.x[16] = 0x1234_5678;
    cpu.x[17] = 0x1122_3344;
    cpu.x[30] = 0x5555_7777;
    cpu
}

#[test]
fn every_hint_and_sb() {
    use Instruction::*;
    let mut nops = Vec::new();
    for n in 0..128 {
        let expected = match n {
            3 => Wfi,
            7 => Pauth {
                op: 16,
                rd: 30,
                rn: 31,
            },
            8 | 10 | 12 | 14 => Pauth {
                op: [0, 1, 4, 5][(n as usize - 8) / 2],
                rd: 17,
                rn: 16,
            },
            24..=31 => Pauth {
                op: [8, 0, 9, 1, 12, 4, 13, 5][n as usize - 24],
                rd: 30,
                rn: 31,
            },
            _ => {
                nops.push(hint(n));
                Nop
            }
        };
        assert_eq!(decode(hint(n)), Ok(expected), "hint #{n}");
    }
    assert_eq!(decode(0xd503_30ff), Ok(Nop));
    nops.push(0xd503_30ff);
    for word in [0xd503_241e, 0xd503_31ff, 0xd503_3f9f, 0x04a0_0000] {
        assert_ne!(decode(word), Ok(Nop));
    }
    let mut expected = signed_cpu();
    let result = run(&nops, expected.clone());
    expected.pc = nops.len() as u64 * 4;
    assert_eq!(result, expected);
    let wfi = compare(&[hint(3)], signed_cpu(), Bus::new(4096), 1, ExitReason::Wfi);
    expected.pc = 4;
    assert_eq!(wfi, expected);
}

#[test]
fn pauth_aliases_match_register_forms_and_restore_pointers() {
    for (pac, aut, rd, rn, op) in [
        (8, 12, 17, 16, 0),
        (10, 14, 17, 16, 1),
        (24, 28, 30, 31, 8),
        (26, 30, 30, 31, 9),
        (25, 29, 30, 31, 0),
        (27, 31, 30, 31, 1),
    ] {
        let cpu = signed_cpu();
        let signed = run(&[hint(pac)], cpu.clone());
        let register = 0xdac1_0000 | (op << 10) | (rn << 5) | rd;
        assert_eq!(signed, run(&[register], cpu.clone()));
        assert_ne!(signed.x[rd as usize], cpu.x[rd as usize]);
        let mut expected = cpu.clone();
        expected.pc = 8;
        assert_eq!(run(&[hint(pac), hint(aut)], cpu.clone()), expected);
        if rd == 30 {
            assert_eq!(run(&[hint(pac), hint(7)], cpu), expected);
        }
    }
}

#[test]
fn authentication_rejects_modified_lr_and_xpaclri_ignores_key_enables() {
    let cpu = signed_cpu();
    let mut signed = run(&[hint(25)], cpu.clone());
    signed.pc = 0;
    signed.x[30] ^= 1 << 48;
    let failed = run(&[hint(29)], signed.clone());
    assert_eq!(failed.x[30], cpu.x[30] | (1 << 61));
    signed.sys.sctlr_el1 = 0;
    let disabled = run(&[hint(25), hint(29)], signed.clone());
    assert_eq!(disabled.x[30], signed.x[30]);
    assert_eq!(run(&[hint(7)], signed).x[30], cpu.x[30]);
}

#[test]
fn id_registers_are_read_only_and_el1_only() {
    let mut user = CpuState::default();
    user.pstate.el = 0;
    user.pstate.spsel = false;
    for id in [
        0xc021, 0xc022, 0xc024, 0xc025, 0xc027, 0xc028, 0xc029, 0xc032, 0xc033, 0xc03b, 0xc03c,
    ] {
        let mut cpu = CpuState::default();
        cpu.x[0] = u64::MAX;
        let mrs = 0xd520_0000 | (id << 5);
        let value = run(&[mrs], cpu.clone()).x[0];
        assert_eq!(value, if id == 0xc028 { 0xf << 36 } else { 0 });
        trap(mrs & !(1 << 21), cpu, 0);
        trap(mrs, user.clone(), 0);
    }
    trap(0xd508_7620, user.clone(), 0);
    trap(0xd50b_7a20, user.clone(), 0x18);
    user.sys.sctlr_el1 = 1 << 26;
    run(&[0xd50b_7a20], user.clone());
    trap(0xd508_7620, user, 0);
}

#[test]
fn ivac_needs_write_permission_and_sets_cache_maintenance_syndrome() {
    // 39-bit VA with an identity-mapped, read-only normal L1 block.
    let mut cpu = CpuState::default();
    cpu.sys.sctlr_el1 = 1;
    cpu.sys.tcr_el1 = 25;
    cpu.sys.ttbr0_el1 = 4096;
    cpu.sys.mair_el1 = 0xff;
    cpu.x[0] = 0x333;
    let mut bus = Bus::new(8192);
    bus.ram[4096..4104].copy_from_slice(&0x481u64.to_le_bytes());
    let state = compare(&[0xd50b_7a20, 0xd508_7620], cpu, bus, 1, ExitReason::Budget);
    assert_eq!(state.sys.esr_el1, 0x9600_014d);
    assert_eq!((state.sys.elr_el1, state.sys.far_el1), (4, 0x333));
}

#[test]
fn prefetch_never_loads_or_updates_base() {
    let mut cpu = CpuState::default();
    cpu.x.fill(u64::MAX);
    let result = run(
        &[0xf980_01d1, 0xf89f_f040, 0xf8a3_6840, 0xd800_0060],
        cpu.clone(),
    );
    cpu.pc = 16;
    assert_eq!(result, cpu);
    assert_ne!(decode(0xf8a3_2840), Ok(Instruction::Nop));
    assert_ne!(decode(0xf940_01d1), Ok(Instruction::Nop));
}

#[test]
fn ordered_scalars_are_aligned_and_do_not_reserve() {
    let mut cpu = CpuState::default();
    cpu.x[0] = 0x8877_6655_4433_2211;
    cpu.x[1] = 512;
    for size in 0..4 {
        let store = 0x089f_fc20 | (size << 30);
        let load = 0x08df_fc22 | (size << 30);
        let result = run(&[store, load], cpu.clone());
        assert_eq!(result.x[2], cpu.x[0] & (u64::MAX >> (64 - (8 << size))));
    }
    // LDAR must not create a reservation. STLR must invalidate an old one.
    let no_reservation = run(&[0xc8df_fc22, 0xc803_7c24], cpu.clone());
    assert_eq!(no_reservation.x[3], 1);
    let invalidated = run(
        &[0xc85f_7c22, 0xc89f_fc20, 0xc803_7c24, 0xc8df_fc22],
        cpu.clone(),
    );
    assert_eq!((invalidated.x[3], invalidated.x[2]), (1, cpu.x[0]));
    cpu.x[1] += 1;
    for (word, iss) in [(0xc8df_fc22, 0x21), (0xc89f_fc20, 0x61)] {
        let s = trap(word, cpu.clone(), 0x25);
        assert_eq!((s.sys.esr_el1 & 0xff, s.sys.far_el1), (iss, 513));
    }
    cpu.sys.sctlr_el1 = 8;
    cpu.sp_el1 = 520;
    trap(0xc8df_ffe2, cpu, 0x26);
}

#[test]
fn unprivileged_transfers_use_el0_tlb_permissions_and_preserve_sp_el1() {
    let mut bus = Bus::new(8192);
    bus.ram[4096..4104].copy_from_slice(&0x401u64.to_le_bytes());
    bus.ram[4104..4112].copy_from_slice(&0x441u64.to_le_bytes());
    let mut cpu = CpuState::default();
    cpu.sys.sctlr_el1 = 1;
    cpu.sys.tcr_el1 = 25;
    cpu.sys.ttbr0_el1 = 4096;
    cpu.sys.mair_el1 = 0xff;
    cpu.x[0] = 0x4000_0208;
    cpu.x[2] = 0xdead_beef_8765_4380;
    cpu.sp_el1 = cpu.x[0];
    let result = compare(
        &[0xf81f_8be2, 0xf85f_8803, 0x38df_8804, 0xb89f_8805],
        cpu.clone(),
        bus.clone(),
        4,
        ExitReason::Budget,
    );
    assert_eq!(result.sp_el1, cpu.sp_el1);
    assert_eq!(result.x[0], cpu.x[0]);
    assert_eq!(
        &result.x[3..6],
        &[cpu.x[2], 0xffff_ff80, 0xffff_ffff_8765_4380]
    );
    // Privileged translation is already cached, and must not leak into STTR.
    cpu.x[0] = 512;
    let fault = compare(&[0xf940_0006, 0xf800_081f], cpu, bus, 1, ExitReason::Budget);
    assert_eq!(fault.sys.esr_el1, 0x9600_004d);
    assert_eq!((fault.sys.elr_el1, fault.sys.far_el1), (4, 512));
}

#[test]
fn signed_pair_loads_and_breakpoint_syndrome() {
    for (word, rn, addr, updated, rd, rt2) in [
        (0x6940_8803, 0, 508, 508, 3, 2),
        (0x69ff_0440, 2, 520, 512, 0, 1),
        (0x68c1_0801, 0, 512, 520, 1, 2),
    ] {
        let mut bus = Bus::new(4096);
        bus.ram[512..520].copy_from_slice(&0x7fff_ffff_8000_0001u64.to_le_bytes());
        let mut cpu = CpuState::default();
        cpu.x[rn] = addr;
        let state = compare(&[word], cpu, bus, 1, ExitReason::Budget);
        assert_eq!(
            (state.x[rd], state.x[rt2], state.x[rn]),
            (0xffff_ffff_8000_0001, 0x7fff_ffff, updated)
        );
    }
    let state = trap(0xd421_0000, CpuState::default(), 0x3c);
    assert_eq!((state.pc, state.sys.esr_el1), (0x200, 0xf200_0800));
}

#[test]
fn os_lock_and_disabled_debug_registers() {
    let mut cpu = CpuState::default();
    cpu.x[0] = 0x1237;
    cpu.x[1] = 0x8005;
    let s = run(
        &[
            0xd510_1380,
            0xd530_1382, // no DoubleLock
            0xd510_1080,
            0xd530_1183, // lock
            0xd510_109f,
            0xd530_1184, // unlock
            0xd510_00bf,
            0xd510_00ff, // disable BCR0 and WCR0
            0xd510_0080,
            0xd510_00c1, // BVR0 and WVR0
            0xd530_0085,
            0xd530_00c6,
            0xd530_00a7,
            0xd530_00e8,
        ],
        cpu.clone(),
    );
    assert_eq!(&s.x[2..9], &[0, 10, 8, 0x1234, 0x8004, 0, 0]);
    trap(0xd530_1080, cpu.clone(), 0);
    trap(0xd510_1180, cpu.clone(), 0);
    for word in [0xd510_00a0, 0xd510_00e0] {
        compare(
            &[word],
            cpu.clone(),
            Bus::new(4096),
            0,
            ExitReason::Unimplemented(word),
        );
    }
}

#[test]
fn linux_612_cache_setup_feature_probe_and_serial() {
    // Independent, synthetic sequence. No kernel, DTB fixture or network.
    let words: [u32; 16] = [
        0xd503_245f, // BTI c
        0xd53b_0021, // CTR_EL0
        0xd508_7620, // DC IVAC, X0 (FDT)
        0xd503_3f9f, // DSB SY
        0xd508_711f, // IC IALLUIS
        0xd503_3fdf, // ISB
        0xd538_0767, // ID_AA64MMFR3_EL1
        0xd538_0648, // ID_AA64ISAR2_EL1
        0xd538_0489, // ID_AA64ZFR0_EL1
        0xd518_c902, // seed Group 1 independently
        0xd518_c89f, // clear ICC_AP0R0_EL1
        0xd538_c883, // read ICC_AP0R0_EL1
        0xd538_c904, // read ICC_AP1R0_EL1
        0xd510_139f, // OSDLR_EL1
        0xd510_109f, // OSLAR_EL1
        0xb900_00c5, // STR W5,[X6] -> PL011
    ];
    for engine in [SmpEngineKind::Interpreter, SmpEngineKind::Jit] {
        let machine = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 16 << 20)).unwrap();
        let mut cpu = machine.initial_cpu_state();
        cpu.x[2] = 8;
        cpu.x[3] = 1;
        cpu.x[5] = u64::from(b'L');
        cpu.x[6] = 0x0900_0000;
        cpu.x[7..10].fill(u64::MAX);
        let payload: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        machine.memory().write_gpa(Gpa(cpu.pc), &payload).unwrap();
        let budget = words.len() as u64;
        let run = Arm64SmpRunner::new(&machine, engine)
            .run(cpu, budget)
            .unwrap();
        let exit = &run.vcpus[0];
        assert_eq!((exit.reason, exit.retired), (ExitReason::Budget, budget));
        let x = &exit.state.x;
        assert_eq!((x[1], x[3], x[4]), (0x8444_c004, 0, 8));
        assert_eq!(&x[7..10], &[0, 0, 0]);
        assert_eq!(machine.uart().drain_tx().unwrap(), b"L");
    }
}
