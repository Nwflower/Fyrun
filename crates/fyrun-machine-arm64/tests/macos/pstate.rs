//! Independent register and immediate encodings used by AArch64 thread switches.
#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
#![deny(unsafe_code)]

use crate::common::*;
use crate::common::{Bus, LeaseBus};
use fyrun_arm64::{CpuState, ExitReason, Interpreter, TranslationMode, default_macos_config};
use fyrun_jit::Tier1JitEngine;
use fyrun_machine_arm64::platform::codec::{CpuStateCodec, restore_smp_vmstate, save_smp_vmstate};
use fyrun_types::VmStateCodec;

const UAO: u64 = 1 << 23;
const DIT: u64 = 1 << 24;
const SSBS: u64 = 1 << 12;
const PAN: u64 = 1 << 22;
const DSSBS: u64 = 1 << 44;
const ERET: u32 = 0xd69f_03e0;

fn compare(cpu: CpuState, mut bus: Bus, words: &[u32], retired: u64) -> CpuState {
    let start = cpu.pc as usize;
    let code = &mut bus.ram[start..start + words.len() * 4];
    for (chunk, word) in code.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        chunk.copy_from_slice(&word.to_le_bytes());
    }
    let cfg = default_macos_config();
    let mut jit = Tier1JitEngine::with_arena(cfg, LeaseBus::from_bus(&bus), 0, 65536).unwrap();
    let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, bus, 0).unwrap();
    vm.replace_state(cpu.clone()).unwrap();
    jit.replace_state(cpu).unwrap();
    let steps = words.len() as u64;
    let out = vm.run(steps).unwrap();
    assert_eq!(
        (out.reason, out.retired),
        (ExitReason::Budget, retired),
        "{words:x?}"
    );
    assert_eq!(jit.run(steps).unwrap(), out, "{words:x?}");
    assert_eq!(vm.state(), jit.state(), "{words:x?}");
    assert!(vm.platform().ram == jit.platform().to_bytes());
    vm.state().clone()
}

fn at_el(el: u8) -> CpuState {
    let mut cpu = CpuState::default();
    cpu.pstate.el = el;
    cpu.pstate.spsel = el == 1;
    cpu
}

#[test]
fn register_masks_immediate_crm_and_zero_register() {
    // MSR from X2, MRS to X3, MSR immediate base.
    for (mask, write, read, imm) in [
        (UAO, 0xd518_4282, 0xd538_4283, 0xd500_407f),
        (DIT, 0xd51b_42a2, 0xd53b_42a3, 0xd503_405f),
        (SSBS, 0xd51b_42c2, 0xd53b_42c3, 0xd503_403f),
    ] {
        for el in u8::from(mask == UAO)..=1 {
            let mut cpu = at_el(el);
            cpu.x[2] = u64::MAX;
            cpu.x[1] = !mask;
            cpu.sp_el0 = u64::MAX;
            cpu.sp_el1 = u64::MAX;
            let mut words = vec![
                write,
                read,
                write - 1,
                read + 1, // RES0 on write and read
                imm | 0x100,
                write | 31,
                read + 2, // XZR clears, independent of SP
                imm | 0x100,
                read | 31,
                read + 3,
            ];
            for crm in 0..16 {
                words.extend([imm | (crm << 8), read + 4 + crm]);
            }
            let s = compare(cpu, Bus::new(4096), &words, words.len() as u64);
            assert_eq!(&s.x[3..7], &[mask, 0, 0, mask]);
            for (crm, value) in s.x[7..23].iter().enumerate() {
                assert_eq!(*value, if crm & 1 == 1 { mask } else { 0 });
            }
            assert_eq!(
                (s.uao, s.dit, s.ssbs),
                (mask == UAO, mask == DIT, mask == SSBS)
            );
            assert_eq!((s.sp_el0, s.sp_el1), (u64::MAX, u64::MAX));
        }
    }
}

#[test]
fn el0_uao_is_undefined_before_operand_access() {
    for word in [0xd518_4282, 0xd538_4283, 0xd500_417f, 0xd500_407f] {
        let mut cpu = at_el(0);
        cpu.x[2] = UAO;
        cpu.x[3] = 0x55;
        cpu.uao = word == 0xd500_407f;
        let s = compare(cpu.clone(), Bus::new(4096), &[word], 0);
        assert_eq!(s.sys.esr_el1, 1 << 25);
        assert_eq!((s.pc, s.sys.elr_el1, s.pstate.el), (0x400, 0, 1));
        assert_eq!(s.sys.spsr_el1 & UAO, if cpu.uao { UAO } else { 0 });
        assert_eq!(s.x, cpu.x);
    }
}

#[test]
fn svc_saves_live_bits_before_entry_and_eret_restores_them() {
    for el in [0, 1] {
        for bits in [UAO | DIT | SSBS, PAN | UAO, DIT | PAN, SSBS, 0] {
            let mut cpu = at_el(el);
            cpu.pan = bits & PAN != 0;
            cpu.uao = bits & UAO != 0;
            cpu.dit = bits & DIT != 0;
            cpu.ssbs = bits & SSBS != 0;
            cpu.sys.sctlr_el1 = if cpu.ssbs { 0 } else { DSSBS };
            let mut entry = compare(cpu.clone(), Bus::new(4096), &[0xd400_0001], 0);
            assert_eq!(
                entry.sys.spsr_el1,
                bits | 0x3c0 | if el == 1 { 5 } else { 0 }
            );
            assert_eq!(entry.sys.elr_el1, 4);
            assert!(entry.pan && !entry.uao);
            assert_eq!((entry.dit, entry.ssbs), (cpu.dit, !cpu.ssbs));
            // Force every saved bit to differ from the handler's current copy.
            entry.pan = !cpu.pan;
            entry.uao = !cpu.uao;
            entry.dit = !cpu.dit;
            let restored = compare(entry, Bus::new(4096), &[ERET], 1);
            assert_eq!((restored.pc, restored.pstate), (4, cpu.pstate));
            assert_eq!(
                (restored.pan, restored.uao, restored.dit, restored.ssbs),
                (cpu.pan, cpu.uao, cpu.dit, cpu.ssbs)
            );
        }
    }
}

#[test]
fn irq_and_fiq_save_the_same_live_bits() {
    use fyrun_machine_arm64::gic::sysreg::ICC_IGRPEN0_EL1;
    for (group, enable, offset) in [(0, ICC_IGRPEN0_EL1, 0x300), (1, ICC_IGRPEN1_EL1, 0x280)] {
        let mut m = build_machine(4, 1);
        m.write_u32(GICD_CTLR, 3).unwrap();
        m.write_u32(GICR0_WAKER, 0).unwrap();
        m.write_u32(GICR0_IGROUPR0, group << 27).unwrap();
        m.write_u32(GICR0_ISENABLER0, 1 << 27).unwrap();
        m.gic().sysreg_write(0, ICC_PMR_EL1, 0xff).unwrap();
        m.gic().sysreg_write(0, enable, 1).unwrap();
        m.write_u32(GICR_BASE + 0x1_0200, 1 << 27).unwrap();
        let mut cpu = CpuState {
            pc: ENTRY_PA,
            uao: true,
            dit: true,
            ssbs: true,
            ..Default::default()
        };
        cpu.pstate.daif = 0;
        cpu.sys.vbar_el1 = VECTOR_PA;
        cpu.sys.esr_el1 = 42;
        let (jit, _) = run_jit(m, cpu, 1);
        let s = jit.state();
        assert_eq!((s.pc, s.sys.elr_el1), (VECTOR_PA + offset, ENTRY_PA));
        assert_eq!((s.sys.esr_el1, s.sys.spsr_el1), (42, UAO | DIT | SSBS | 5));
        assert!(s.pan && !s.uao && s.dit && !s.ssbs);
    }
}

#[test]
fn uao_selects_privileged_permissions_and_pan_even_with_warm_translations() {
    // 39-bit VA, L1 block 0 EL1 only, block 1 EL0 accessible. Both map to PA 0.
    let mut bus = Bus::new(8192);
    bus.ram[4096..4104].copy_from_slice(&0x401u64.to_le_bytes());
    bus.ram[4104..4112].copy_from_slice(&0x441u64.to_le_bytes());
    let mut cpu = CpuState::default();
    cpu.sys.sctlr_el1 = 1;
    cpu.sys.tcr_el1 = 25;
    cpu.sys.ttbr0_el1 = 4096;
    cpu.sys.mair_el1 = 0xff;
    cpu.x[0] = 512;
    cpu.x[2] = 0xabcd;
    let sttr = 0xf800_0802;
    let ldtr = 0xf840_0803;
    for (op, iss) in [(sttr, 0x4d), (ldtr, 0xd)] {
        let words = [0xd500_417f, sttr, ldtr, 0xd500_407f, op];
        let s = compare(cpu.clone(), bus.clone(), &words, 4);
        assert_eq!(s.x[3], cpu.x[2]);
        assert_eq!((s.sys.elr_el1, s.sys.far_el1), (16, 512));
        assert_eq!(s.sys.esr_el1, 0x9600_0000 | iss);

        // PAN blocks privileged transfers to user pages, including UAO overrides.
        let mut pan = cpu.clone();
        pan.pan = true;
        pan.x[0] += 1 << 30;
        let s = compare(pan, bus.clone(), &[sttr, ldtr, 0xd500_417f, op], 3);
        assert_eq!(s.x[3], cpu.x[2]);
        assert_eq!(s.sys.esr_el1, 0x9600_0000 | iss);
        assert_eq!(s.sys.spsr_el1 & (UAO | PAN), UAO | PAN);

        // An EL0 return may carry UAO=1, but it cannot elevate an EL0 transfer.
        let mut user = cpu.clone();
        user.pstate = at_el(0).pstate;
        user.uao = true;
        let mut user_bus = bus.clone();
        user_bus.ram[4096..4104].copy_from_slice(&0x441u64.to_le_bytes());
        user_bus.ram[4104..4112].copy_from_slice(&0x401u64.to_le_bytes());
        user.x[0] += 1 << 30;
        let s = compare(user, user_bus, &[op], 0);
        assert_eq!(s.sys.esr_el1, 0x9200_0000 | iss);
    }
}

#[test]
fn cpu_v5_strict_flags_and_v4_migration_are_transactional() {
    let codec = CpuStateCodec::new("cpu0", CpuState::default());
    for bits in 1..8 {
        let mut state = CpuState {
            pan: bits == 7,
            uao: bits & 1 != 0,
            dit: bits & 2 != 0,
            ssbs: bits & 4 != 0,
            ..Default::default()
        };
        state.sys.spsr_el1 = UAO | SSBS | DIT | PAN;
        let source = CpuStateCodec::new("cpu0", state.clone());
        let mut bytes = Vec::new();
        source.save_to(&mut bytes).unwrap();
        assert_eq!((source.state_version(), bytes.len()), (5, 1076));
        assert_eq!(
            &bytes[1072..],
            &[
                state.pan as u8,
                state.uao as u8,
                state.dit as u8,
                state.ssbs as u8
            ]
        );
        codec.load_from(5, &mut bytes.as_slice()).unwrap();
        assert_eq!(codec.take().unwrap(), state);
        let reject = |version, mut data: &[u8]| {
            assert!(codec.load_from(version, &mut data).is_err());
            assert_eq!(codec.take().unwrap(), state);
        };
        reject(4, &bytes);
        reject(5, &bytes[..1075]);
        let mut extra = bytes.clone();
        extra.push(0);
        reject(5, &extra);
        for offset in [279, 1072, 1073, 1074, 1075] {
            let mut bad = bytes.clone();
            bad[4] = 42;
            bad[offset] = 2;
            reject(5, &bad);
        }
        bytes.truncate(1073);
        bytes[..4].copy_from_slice(&4u32.to_le_bytes());
        for offset in [279, 1072] {
            let mut bad = bytes.clone();
            bad[offset] = 255;
            reject(4, &bad);
        }
        codec.load_from(4, &mut bytes.as_slice()).unwrap();
        assert_eq!(
            codec.take().unwrap(),
            CpuState {
                uao: false,
                dit: false,
                ssbs: false,
                ..state
            }
        );
    }
}

#[test]
fn smp_snapshot_preserves_mixed_v4_and_v5_cpus() {
    let src = build_machine(4, 2);
    let mut cpus = [src.initial_cpu_state(), src.initial_cpu_state()];
    cpus[0].pan = true;
    cpus[1].uao = true;
    cpus[1].dit = true;
    cpus[1].ssbs = true;
    let bytes = save_smp_vmstate(&src, &cpus).unwrap();
    let dst = build_machine(4, 2);
    assert_eq!(restore_smp_vmstate(&dst, &bytes).unwrap(), cpus);
}
