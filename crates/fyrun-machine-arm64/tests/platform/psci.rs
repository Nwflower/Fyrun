use crate::common::*;
use fyrun_arm64::ExitReason;
use fyrun_machine_arm64::platform::psci::{PSCI_CPU_OFF, PSCI_SYSTEM_OFF, PSCI_SYSTEM_RESET};

const SECONDARY_ENTRY: u64 = RAM_BASE + 0x5000;
const CONTEXT_ID: u64 = 0x1234_5678;

fn psci_program() -> Vec<u32> {
    let mut asm = Asm::new();

    asm.mov_imm(0, 0x8400_0000);
    asm.hvc(0);
    store_result(&mut asm, 0, 0);

    asm.mov_imm(0, 0x8400_0000);
    asm.smc(0);
    store_result(&mut asm, 0, 1);

    asm.mov_imm(0, 0x8400_000A);
    asm.mov_imm(1, 0xC400_0003);
    asm.hvc(0);
    store_result(&mut asm, 0, 2);

    asm.mov_imm(0, 0x8400_000A);
    asm.mov_imm(1, 0x8400_00FF);
    asm.hvc(0);
    store_result(&mut asm, 0, 3);

    asm.mov_imm(0, 0xC400_0003);
    asm.mov_imm(1, 1);
    asm.mov_imm(2, SECONDARY_ENTRY);
    asm.mov_imm(3, CONTEXT_ID);
    asm.hvc(0);
    store_result(&mut asm, 0, 4);

    asm.mov_imm(0, 0xC400_0004);
    asm.mov_imm(1, 1);
    asm.mov_imm(2, 0);
    asm.hvc(0);
    store_result(&mut asm, 0, 5);

    asm.mov_imm(0, 0xC400_0004);
    asm.mov_imm(1, 0);
    asm.mov_imm(2, 0);
    asm.hvc(0);
    store_result(&mut asm, 0, 6);

    asm.mov_imm(0, 0xC400_0003);
    asm.mov_imm(1, 1);
    asm.mov_imm(2, SECONDARY_ENTRY);
    asm.mov_imm(3, CONTEXT_ID);
    asm.hvc(0);
    store_result(&mut asm, 0, 7);

    asm.mov_imm(0, 0xC400_0003);
    asm.mov_imm(1, 5);
    asm.mov_imm(2, SECONDARY_ENTRY);
    asm.mov_imm(3, CONTEXT_ID);
    asm.hvc(0);
    store_result(&mut asm, 0, 8);

    asm.mov_imm(0, PSCI_SYSTEM_OFF);
    asm.smc(0);
    asm.label("halt");
    asm.b("halt");
    asm.finish()
}

#[test]
fn interpreter_psci_v11_calls_cpu_on_and_system_off() {
    let machine = build_machine(TEST_RAM_MIB, 2);
    write_words(machine.memory(), ENTRY_PA, &psci_program());
    let cpu = machine.initial_cpu_state();
    let (vm, outcome) = run_interpreter(machine, cpu, 500);
    assert_eq!(outcome.reason, ExitReason::SystemOff);
    let memory = vm.platform().memory();
    assert_eq!(read_u64(memory, RESULT_PA), 0x0001_0001);
    assert_eq!(read_u64(memory, RESULT_PA + 8), 0x0001_0001);
    assert_eq!(read_u64(memory, RESULT_PA + 16), 0);
    assert_eq!(read_u64(memory, RESULT_PA + 24), u64::MAX);
    assert_eq!(read_u64(memory, RESULT_PA + 32), 0);
    assert_eq!(read_u64(memory, RESULT_PA + 40), 0);
    assert_eq!(read_u64(memory, RESULT_PA + 48), 0);
    assert_eq!(read_u64(memory, RESULT_PA + 56), u64::MAX - 3);
    assert_eq!(read_u64(memory, RESULT_PA + 64), u64::MAX - 1);
    let psci = vm.platform().psci();
    assert!(psci.system_off().unwrap());
    assert_eq!(psci.power_state(1).unwrap(), Some(0));
    let start = psci.take_secondary_start(1).unwrap().unwrap();
    assert_eq!(start.entry, SECONDARY_ENTRY);
    assert_eq!(start.context_id, CONTEXT_ID);
    assert!(psci.secondary_start(1).unwrap().is_none());
}

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
#[test]
fn jit_psci_v11_calls_cpu_on_and_system_off() {
    let machine = build_machine(TEST_RAM_MIB, 2);
    write_words(machine.memory(), ENTRY_PA, &psci_program());
    let cpu = machine.initial_cpu_state();
    let (engine, outcome) = run_jit(machine, cpu, 500);
    assert_eq!(outcome.reason, ExitReason::SystemOff);
    let memory = engine.platform().memory();
    assert_eq!(read_u64(memory, RESULT_PA), 0x0001_0001);
    assert_eq!(read_u64(memory, RESULT_PA + 8), 0x0001_0001);
    assert_eq!(read_u64(memory, RESULT_PA + 32), 0);
    assert_eq!(read_u64(memory, RESULT_PA + 40), 0);
    let start = engine
        .platform()
        .psci()
        .secondary_start(1)
        .unwrap()
        .unwrap();
    assert_eq!(start.entry, SECONDARY_ENTRY);
    assert_eq!(start.context_id, CONTEXT_ID);
}

fn psci_call_program(fn_id: u64, conduit_smc: bool) -> Vec<u32> {
    let mut asm = Asm::new();
    asm.mov_imm(0, fn_id);
    if conduit_smc {
        asm.smc(0);
    } else {
        asm.hvc(0);
    }
    asm.label("halt");
    asm.b("halt");
    asm.finish()
}

#[test]
fn psci_cpu_off_via_smc_and_system_reset_via_hvc() {
    let machine = build_machine(TEST_RAM_MIB, 2);
    write_words(
        machine.memory(),
        ENTRY_PA,
        &psci_call_program(PSCI_CPU_OFF, true),
    );
    let cpu = machine.initial_cpu_state();
    let (vm, outcome) = run_interpreter(machine, cpu, 50);
    assert_eq!(outcome.reason, ExitReason::CpuOff);
    assert_eq!(vm.platform().psci().last_cpu_off().unwrap(), Some(0));
    assert_eq!(vm.platform().psci().power_state(0).unwrap(), Some(1));

    let machine = build_machine(TEST_RAM_MIB, 2);
    write_words(
        machine.memory(),
        ENTRY_PA,
        &psci_call_program(PSCI_SYSTEM_RESET, false),
    );
    let cpu = machine.initial_cpu_state();
    let (vm, outcome) = run_interpreter(machine, cpu, 50);
    assert_eq!(outcome.reason, ExitReason::SystemReset);
    assert!(vm.platform().psci().system_reset().unwrap());
}

#[test]
fn pac_hvc_requires_immediate_zero_and_a_live_key_bank() {
    use fyrun_arm64::{HvcOutcome, PauthKeys, Platform};
    use fyrun_machine_arm64::{Arm64Machine, Arm64MachineConfig};
    let mut machine = Arm64Machine::new(Arm64MachineConfig::vmapple(8 << 20)).unwrap();
    let mut keys = PauthKeys::default();
    let mut regs = [0; 31];
    regs[0] = 0xc100_0000;
    assert_eq!(
        machine.hvc_with_pauth(0, 1, &mut regs, &mut keys).unwrap(),
        HvcOutcome::Exit
    );
    assert_eq!(regs[0], 0xc100_0000);
    assert_eq!(keys, PauthKeys::default());
    machine.hvc(0, 0, &mut regs).unwrap();
    assert_eq!(regs[0], u64::MAX);
    regs[0] = 0xc100_0000;
    machine.hvc_with_pauth(0, 0, &mut regs, &mut keys).unwrap();
    assert_eq!(regs[0], 0);
    assert_ne!(keys, PauthKeys::default());
}

#[test]
fn psci_v3_rejects_invalid_fields_without_changing_live_state() {
    use fyrun_machine_arm64::{Arm64Machine, Arm64MachineConfig, platform::psci::PSCI_CPU_ON_64};
    use fyrun_types::VmStateCodec;

    let machine = Arm64Machine::new(Arm64MachineConfig::vmapple(8 << 20).with_vcpus(2)).unwrap();
    let psci = machine.psci();
    assert_eq!(psci.state_version(), 3);
    let save = || {
        let mut bytes = Vec::new();
        psci.save_to(&mut bytes).unwrap();
        bytes
    };
    let mut regs = [0; 31];
    regs[..4].copy_from_slice(&[PSCI_CPU_ON_64, 1, SECONDARY_ENTRY, CONTEXT_ID]);
    psci.handle(0, &mut regs).unwrap();
    assert_eq!(regs[0], 0);
    let candidate = save();

    // Keep a distinct live power state, last_cpu_off and reset flag during each failed load.
    regs[0] = PSCI_CPU_OFF;
    psci.handle(1, &mut regs).unwrap();
    regs[0] = PSCI_SYSTEM_RESET;
    psci.handle(0, &mut regs).unwrap();
    let prior = save();
    assert_ne!(candidate, prior);
    psci.load_from(3, &mut prior.as_slice()).unwrap();
    assert_eq!(save(), prior);

    // u16 count, two power bytes, CPU0's empty start, CPU1's valid marker.
    let entry = 2 + 2 + (1 + 8 + 8) + 1;
    let flags = entry + 8 + 8 + 5 * 16;
    assert_eq!(&candidate[entry..entry + 8], &SECONDARY_ENTRY.to_le_bytes());
    assert_eq!(&candidate[flags..flags + 4], &[0, 0, 0xff, 0xff]);
    for (field, at, value) in [
        ("system_off", flags, &[0xff][..]),
        ("system_reset", flags + 1, &[2]),
        ("last_cpu_off", flags + 2, &[2, 0]),
        ("entry", entry, &[2]),
    ] {
        let mut bad = candidate.clone();
        bad[at..at + value.len()].copy_from_slice(value);
        assert!(psci.load_from(3, &mut bad.as_slice()).is_err(), "{field}");
        assert_eq!(save(), prior, "{field}");
    }
    psci.load_from(3, &mut candidate.as_slice()).unwrap();
    assert_eq!(save(), candidate);
}
