//! R1 machine restore, native permission and error-path regressions.
#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]

use crate::common::*;
use fyrun_arm64::{CpuState, ExitReason, Interpreter, PauthKeys, TranslationMode};
use fyrun_jit::Tier1JitEngine;
use fyrun_machine_arm64::{
    Arm64Machine, Arm64SmpRunner, SmpEngineKind,
    platform::{codec::CpuStateCodec, psci::PSCI_CPU_ON_64, snapshot},
};
use fyrun_types::{Gpa, GuestMemory, VmStateCodec, VmmError};

fn interp(
    m: &Arm64Machine,
) -> Interpreter<fyrun_machine_arm64::platform::machine::Arm64VcpuPlatform> {
    Interpreter::new(
        m.config().exec_config,
        TranslationMode::SoftTlb,
        m.vcpu_platform(0).unwrap(),
        0,
    )
    .unwrap()
}

fn mapped(m: &Arm64Machine, op: u32) -> CpuState {
    let mut s = m.initial_cpu_state();
    s.pc = 0;
    s.sys.sctlr_el1 = 1;
    s.sys.tcr_el1 = (5 << 32) | (2 << 30) | (25 << 16) | 25;
    s.sys.ttbr0_el1 = RAM_BASE + 0x3000;
    s.sys.mair_el1 = 255;
    for (off, val) in [
        (0x3000, RAM_BASE + 0x4003),
        (0x4000, RAM_BASE + 0x5003),
        (0x5000, ENTRY_PA + 0x483),
        (0x5008, RESULT_PA + 0x443),
        (0x8000, 77),
    ] {
        m.memory()
            .write_gpa(Gpa(RAM_BASE + off), &val.to_le_bytes())
            .unwrap();
    }
    s.x[0] = 42;
    s.x[1] = 0x1000;
    write_words(m.memory(), ENTRY_PA, &[0xd500_419f, op]); // MSR PAN,#1
    s
}

#[test]
fn current_pan_survives_full_snapshot_and_warm_state_replacement() {
    for op in [0xf940_0020, 0xf900_0020] {
        let src = build_machine(4, 1);
        let mut vm = interp(&src);
        vm.replace_state(mapped(&src, op)).unwrap();
        assert_eq!(vm.run(1).unwrap().retired, 1);
        assert!(vm.state().pan);
        assert_eq!(vm.state().sys.spsr_el1 & (1 << 22), 0);
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .unwrap()
            .join(".debug")
            .join(format!("r1-pan-{}-{op}.snapshot", std::process::id()));
        snapshot::save_snapshot(&src, std::slice::from_ref(vm.state()), &path).unwrap();
        let dst = build_machine(4, 1);
        let restored = snapshot::load_snapshot(&dst, &path, &[]);
        std::fs::remove_file(path).unwrap();
        let state = restored.unwrap().remove(0);
        assert_eq!(state, *vm.state());
        let mut reference = interp(&dst);
        let mut jit =
            Tier1JitEngine::new(dst.config().exec_config, dst.vcpu_platform(0).unwrap(), 0)
                .unwrap();
        let mut warm = state.clone();
        warm.pan = false;
        warm.x[0] = 77;
        reference.replace_state(warm.clone()).unwrap();
        jit.replace_state(warm).unwrap();
        assert_eq!(reference.run(1).unwrap().retired, 1);
        assert_eq!(jit.run(1).unwrap().retired, 1);
        reference.replace_state(state.clone()).unwrap();
        jit.replace_state(state).unwrap();
        assert_eq!(reference.run(1).unwrap().retired, 0);
        assert_eq!(jit.run(1).unwrap().retired, 0);
        assert_eq!(reference.state(), jit.state());
        let fault = jit.state();
        assert_eq!(fault.sys.esr_el1 >> 26, 0x25);
        assert_eq!(
            fault.sys.esr_el1 & 127,
            if op == 0xf900_0020 { 79 } else { 15 }
        );
        assert_eq!((fault.sys.elr_el1, fault.sys.far_el1), (4, 0x1000));
        assert_ne!(fault.sys.spsr_el1 & (1 << 22), 0);
        assert_eq!((fault.x[0], read_u64(dst.memory(), RESULT_PA)), (42, 77));
    }
}

#[test]
fn strict_pan_v4_and_legacy_migration_clear_previous_pan() {
    let state = CpuState {
        pan: true,
        ..Default::default()
    };
    let codec = CpuStateCodec::new("cpu0", state.clone());
    let mut v4 = Vec::new();
    codec.save_to(&mut v4).unwrap();
    assert_eq!((codec.state_version(), v4.len(), v4[1072]), (4, 1073, 1));
    for tail in [&[][..], &[2], &[0, 0]] {
        let mut invalid = v4[..1072].to_vec();
        invalid.extend_from_slice(tail);
        assert!(codec.load_from(4, &mut invalid.as_slice()).is_err());
        assert_eq!(codec.take().unwrap(), state);
    }
    let mut legacy = v4[..1072].to_vec();
    for version in [3u32, 2, 1] {
        if version == 2 {
            legacy.truncate(1008);
        }
        if version == 1 {
            legacy.drain(792..800);
        }
        legacy[..4].copy_from_slice(&version.to_le_bytes());
        codec.load_from(4, &mut v4.as_slice()).unwrap();
        assert!(codec.take().unwrap().pan);
        codec.load_from(version, &mut legacy.as_slice()).unwrap();
        assert!(!codec.take().unwrap().pan);
    }
}

fn cpu_on(m: &Arm64Machine, keys: PauthKeys) -> CpuState {
    let mut s = m.initial_cpu_state();
    s.keys = keys;
    s.x[..4].copy_from_slice(&[PSCI_CPU_ON_64, 1, RESULT_PA, 0x8400_0008]);
    write_words(m.memory(), ENTRY_PA, &[0xd400_0002, 0x1400_0000]);
    let mut vm = interp(m);
    vm.replace_state(s).unwrap();
    vm.run(1).unwrap();
    vm.state().clone()
}

#[test]
fn pending_cpu_on_keys_are_transactional_and_delivered_once() {
    let keys = PauthKeys {
        ia: 1 << 100,
        ib: 2 << 80,
        da: 3 << 70,
        db: 4 << 64,
        ga: u128::MAX,
    };
    let src = build_machine(4, 2);
    let mut bsp = cpu_on(&src, keys.clone());
    assert_eq!(bsp.x[0], 0);
    bsp.keys = PauthKeys::default();
    assert_ne!(cpu_on(&src, bsp.keys.clone()).x[0], 0);
    let saved = src.save_smp_vmstate(&[bsp, CpuState::default()]).unwrap();
    for kind in [SmpEngineKind::Interpreter, SmpEngineKind::Jit] {
        let dst = build_machine(4, 2);
        if kind == SmpEngineKind::Jit {
            assert_eq!(cpu_on(&dst, PauthKeys::default()).x[0], 0);
            assert!(dst.restore_smp_vmstate(&saved[..saved.len() - 1]).is_err());
            assert_eq!(
                dst.psci().secondary_start(1).unwrap().unwrap().keys,
                PauthKeys::default()
            );
        }
        let cpus = dst.restore_smp_vmstate(&saved).unwrap();
        write_words(dst.memory(), ENTRY_PA + 4, &[0x1400_0000]);
        write_words(dst.memory(), RESULT_PA, &[0xd400_0002]);
        let exits = Arm64SmpRunner::new(&dst, kind)
            .run_restored(&cpus, 2_000_000)
            .unwrap();
        let ap = &exits.vcpus[1];
        assert!(ap.started);
        assert_eq!(ap.reason, ExitReason::SystemOff);
        assert_eq!(ap.state.keys, keys);
        assert!(dst.psci().secondary_start(1).unwrap().is_none());
    }
}

#[test]
fn psci_v1_replaces_pending_keys_with_zero_and_rejects_bad_v2() {
    let m = build_machine(4, 2);
    let keys = PauthKeys {
        ga: 123,
        ..Default::default()
    };
    cpu_on(&m, keys.clone());
    let psci = m.psci();
    let mut bytes = vec![];
    psci.save_to(&mut bytes).unwrap();
    assert_eq!(psci.state_version(), 2);
    let n = bytes.len();
    assert!(psci.load_from(2, &mut &bytes[..n - 1]).is_err());
    assert_eq!(psci.secondary_start(1).unwrap().unwrap().keys, keys);
    bytes.drain(n - 84..n - 4);
    psci.load_from(1, &mut bytes.as_slice()).unwrap();
    assert_eq!(
        psci.take_secondary_start(1).unwrap().unwrap().keys,
        PauthKeys::default()
    );
}

#[test]
fn exclusive_failure_commits_native_prefix_on_both_entries() {
    for probe in [false, true] {
        let m = build_machine(4, 1);
        let mut jit =
            Tier1JitEngine::new(m.config().exec_config, m.vcpu_platform(0).unwrap(), 0).unwrap();
        let mut s = m.initial_cpu_state();
        s.x[1] = RESULT_PA;
        write_words(
            m.memory(),
            ENTRY_PA,
            &[0xf940_0020, 0xf940_0020, 0xd280_0542, 0xd503_3f5f],
        );
        jit.replace_state(s).unwrap();
        jit.run(1).unwrap();
        let monitor = m.monitor().clone();
        let poisoned = std::thread::spawn(move || {
            monitor.record_with::<VmmError>(0, RESULT_PA, 8, || {
                std::panic::resume_unwind(Box::new("poison monitor"))
            })
        })
        .join();
        assert!(poisoned.is_err());
        let before = jit.stats();
        let err = if probe {
            jit.run_one_block_checking_xmm(3).unwrap_err()
        } else {
            jit.run(3).unwrap_err()
        };
        assert!(err.to_string().contains("poisoned"));
        assert_eq!(jit.stats().native_retired - before.native_retired, 2);
        assert_eq!(jit.stats().fast_hits - before.fast_hits, 1);
        assert_eq!((jit.state().pc, jit.state().x[2]), (ENTRY_PA + 12, 42));
        m.monitor().clear_all_recover_poison();
    }
}
