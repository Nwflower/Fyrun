use crate::{JitPlatform, Tier1JitEngine};
use fyrun_arm64::native::PacHvcFast;
use fyrun_arm64::{Interpreter, PauthKeys, PauthPolicy, TranslationMode};
use fyrun_machine_arm64::{Arm64Machine, Arm64MachineConfig, platform::RAM_BASE};
use fyrun_types::{Gpa, GuestMemory, VmStateCodec, VmmError};
use std::sync::Arc;

const INIT: u64 = 0xc100_0000;
const HVC: u32 = 0xd400_0002;
const MOV_ID: u32 = 0xaa0a_03e0; // MOV X0, X10
const CMP: u32 = 0xf100_043f; // CMP X1, #1

fn machine(cpus: u16, words: &[u32]) -> Result<Arm64Machine, VmmError> {
    let mut config = Arm64MachineConfig::vmapple(8 << 20).with_vcpus(cpus);
    config.exec_config.pauth_policy = PauthPolicy::FullQarma5;
    let m = Arm64Machine::new(config)?;
    let bytes: Vec<_> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    m.memory().write_gpa(Gpa(RAM_BASE), &bytes)?;
    Ok(m)
}

fn snapshot(m: &Arm64Machine) -> Result<Vec<u8>, VmmError> {
    let mut bytes = Vec::new();
    m.psci().save_to(&mut bytes)?;
    Ok(bytes)
}

#[test]
fn native_calls_rotate_keys_in_block_and_preserve_host_and_guest_registers() -> Result<(), VmmError>
{
    for (cpus, guarded) in [(1, false), (2, false), (2, true)] {
        let id = cpus - 1;
        let mut words = vec![
            0x9100_43ff, // ADD SP, SP, #16
            0x4ea1_8400, // ADD V0.4S, V0.4S, V1.4S
            0x9100_0421, // ADD X1, X1, #1
            0x9100_0442, // ADD X2, X2, #1
            0x9100_0463, // ADD X3, X3, #1
            MOV_ID,
            CMP,
            HVC,
            0x9a1f_03e9, // ADC X9, XZR, XZR
            0x4ea1_8400,
        ];
        for op in 0..4 {
            words.extend([
                0xdac1_0024 | (op << 10), // PAC{I,D}{A,B} X4, X1
                0xaa04_03ec + op,         // MOV X12..X15, X4
                0xdac1_1024 | (op << 10), // AUT{I,D}{A,B} X4, X1
            ]);
        }
        let n = words.len() as u64;
        let (m, reference) = (machine(cpus, &words)?, machine(cpus, &words)?);
        let cfg = m.config().exec_config;
        let mut jit = Tier1JitEngine::new(cfg, m.vcpu_platform(id)?, id)?;
        jit.enable_telemetry();
        let mut vm = Interpreter::new(
            cfg,
            TranslationMode::SoftTlb,
            reference.vcpu_platform(id)?,
            id,
        )?;
        if guarded {
            m.monitor()
                .record_with::<VmmError>(0, RAM_BASE + 0x4000, 8, || Ok(0))??;
        }
        let mut s = m.initial_cpu_state();
        s.sys.cpacr_el1 = 3 << 20;
        s.sys.sctlr_el1 = (3 << 30) | (1 << 27) | (1 << 13);
        s.sys.tcr_el1 = 25 | (16 << 16);
        s.x = std::array::from_fn(|i| 0x1234 + i as u64);
        s.v = std::array::from_fn(|i| u128::MAX - i as u128);
        for (function, arg) in [(0, 0), (1, 0), (3, 1234), (4, 5678), (5, 1), (5, 0), (5, 2)] {
            s.pc = RAM_BASE;
            s.x[10] = INIT + function;
            s.x[1] = (arg as u64).wrapping_sub(1);
            for probe in [false, true] {
                jit.replace_state(s.clone())?;
                vm.replace_state(s.clone())?;
                let expected = vm.run(n)?;
                let before = jit.stats();
                if probe {
                    assert_eq!(jit.run_one_block_checking_xmm(n)?, (n, true));
                } else {
                    assert_eq!(jit.run(n)?, expected);
                    assert_eq!(jit.stats().native_entries - before.native_entries, 1);
                    assert_eq!(
                        jit.stats().smp_guarded_entries - before.smp_guarded_entries,
                        u64::from(guarded)
                    );
                }
                assert_eq!(jit.stats().slow_steps, 0);
                assert_eq!(jit.state(), vm.state());
                assert_eq!(
                    jit.state().x[0],
                    if function == 5 && arg > 1 {
                        u64::MAX - 1
                    } else {
                        0
                    }
                );
                assert_eq!(jit.state().x[4], s.x[4]);
                assert_ne!(jit.state().x[12], s.x[4]);
                assert_eq!(snapshot(&m)?, snapshot(&reference)?);
            }
            s = vm.state().clone();
        }
    }
    Ok(())
}

#[test]
fn warm_hvc_loop_chains_across_both_smp_store_modes() -> Result<(), VmmError> {
    let words = [MOV_ID, HVC, 0xd65f_03c0]; // RET
    let m = machine(2, &words)?;
    let mut s = m.initial_cpu_state();
    (s.pc, s.x[10], s.x[1], s.x[30]) = (RAM_BASE, INIT + 3, 42, RAM_BASE);
    let mut jit = Tier1JitEngine::new(m.config().exec_config, m.vcpu_platform(0)?, 0)?;
    jit.enable_telemetry();
    jit.replace_state(s)?;
    jit.run(300)?;
    let before = jit.stats();
    assert_eq!(before.smp_guarded_entries, 0);
    m.monitor()
        .record_with::<VmmError>(1, RAM_BASE + 0x4000, 8, || Ok(0))??;
    assert_eq!(jit.run(300)?.retired, 300);
    assert!(jit.stats().smp_guarded_entries > 0);
    assert!(jit.stats().chained_transitions > before.chained_transitions);
    assert_eq!(jit.stats().compiled_blocks, before.compiled_blocks);
    assert_eq!(jit.stats().slow_steps, 0);
    Ok(())
}

#[test]
fn other_hvcs_and_el0_take_precise_slow_exit() -> Result<(), VmmError> {
    for (function, imm, el) in [
        (0x8400_0000, 0, 1),
        (INIT + 2, 0, 1),
        (INIT, 1, 1),
        (INIT, 0, 0),
    ] {
        let m = machine(1, &[MOV_ID, CMP, HVC | imm << 5, 0x9100_0400])?;
        let mut s = m.initial_cpu_state();
        (s.pc, s.x[10], s.pstate.el, s.pstate.spsel) = (RAM_BASE, function, el, el == 1);
        let cfg = m.config().exec_config;
        let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, m.vcpu_platform(0)?, 0)?;
        let mut jit = Tier1JitEngine::new(cfg, m, 0)?;
        vm.replace_state(s.clone())?;
        jit.replace_state(s)?;
        assert_eq!(jit.run(3)?, vm.run(3)?);
        assert_eq!(jit.state(), vm.state());
        assert_eq!(jit.stats().slow_steps, 1);
        if el == 0 {
            assert_eq!(
                (jit.state().sys.esr_el1, jit.state().sys.elr_el1),
                (1 << 25, RAM_BASE + 8)
            );
        }
    }
    let linux = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20))?;
    assert!(linux.pac_hvc_fast().is_none());
    Ok(())
}

#[test]
fn handler_decline_retries_but_host_failure_commits_only_the_prefix() -> Result<(), VmmError> {
    struct DeclineOrFail;
    impl PacHvcFast for DeclineOrFail {
        fn handle_pac_hvc(
            &self,
            _: u16,
            x: &mut [u64; 31],
            _: &mut PauthKeys,
        ) -> Result<bool, VmmError> {
            if x[0] == INIT + 1 {
                return Ok(false);
            }
            Err(VmmError::Device("PAC failure".into()))
        }
    }
    let m = machine(1, &[MOV_ID, CMP, HVC])?;
    let mut s = m.initial_cpu_state();
    (s.pc, s.x[10], s.x[1]) = (RAM_BASE, INIT, 1);
    let mut jit = Tier1JitEngine::new(m.config().exec_config, m, 0)?;
    jit.replace_state(s.clone())?;
    jit.jit_ctx.pac_hvc = Some(Arc::new(DeclineOrFail));
    assert!(matches!(jit.run(3), Err(VmmError::Device(e)) if e == "PAC failure"));
    assert_eq!(
        (jit.state().pc, jit.state().x[0], jit.state().pstate.nzcv),
        (RAM_BASE + 8, INIT, 6)
    );
    assert_eq!((jit.stats().native_retired, jit.stats().slow_steps), (2, 0));
    s.x[10] = INIT + 1;
    jit.replace_state(s)?;
    assert_eq!(jit.run(3)?.retired, 3);
    assert_eq!(jit.stats().slow_steps, 1);
    assert_eq!(jit.state().x[0], 0);
    assert_ne!(jit.state().x[2], 0);
    assert_ne!(jit.state().x[3], 0);
    Ok(())
}
