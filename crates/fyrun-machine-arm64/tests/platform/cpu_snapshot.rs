use crate::common::*;
use fyrun_arm64::{CpuState, Interpreter, SystemState, TranslationMode};
use fyrun_machine_arm64::platform::codec::CpuStateCodec;
use fyrun_types::VmStateCodec;

#[test]
fn cpu_v3_msr_snapshot_mrs_and_strict_legacy_decode() {
    let machine = build_machine(TEST_RAM_MIB, 2);
    let ids = [
        0xd000u32, 0xc681, 0xc3a0, 0xc081, 0xc288, 0xc289, 0xc518, 0x8012,
    ];
    let mut cpu = machine.initial_cpu_state();
    let values = std::array::from_fn::<_, 8, _>(|i| 0xfedc_ba98_7654_3200u64 + i as u64);
    cpu.x[..8].copy_from_slice(&values);
    cpu.fpcr = 0x0340_0000;
    cpu.fpsr = 0x0800_0001;
    cpu.keys.ga = u128::MAX;
    let mut program = Vec::new();
    for (op, rd) in [(0xd510_0000, 0), (0xd530_0000, 8)] {
        for (n, id) in ids.iter().enumerate() {
            program.push(op | id << 5 | (rd + n as u32));
        }
    }
    write_words(machine.memory(), ENTRY_PA, &program);
    let mut vm = Interpreter::new(
        machine.config().exec_config,
        TranslationMode::SoftTlb,
        machine.vcpu_platform(0).unwrap(),
        0,
    )
    .unwrap();
    vm.replace_state(cpu).unwrap();
    assert_eq!(vm.run(8).unwrap().retired, 8);
    let mut saved = vm.state().clone();
    assert_eq!(saved.system_state.contextidr_el1, values[1] & 0xffff_ffff);
    assert_eq!(saved.system_state.par_el1, values[2]);
    // Even high bits normally masked by guest MSR must survive the codec.
    saved.system_state = SystemState {
        csselr_el1: values[0],
        contextidr_el1: values[1],
        par_el1: values[2],
        actlr_el1: values[3],
        afsr0_el1: values[4],
        afsr1_el1: values[5],
        amair_el1: values[6],
        mdscr_el1: values[7],
    };
    let mut secondary = saved.clone();
    secondary.system_state.par_el1 = 17;
    let bytes = machine
        .save_smp_vmstate(&[saved.clone(), secondary.clone()])
        .unwrap();
    vm.replace_state(CpuState::default()).unwrap();
    let cpus = machine.restore_smp_vmstate(&bytes).unwrap();
    assert_eq!(cpus, [saved.clone(), secondary]);
    vm.replace_state(cpus[0].clone()).unwrap();
    assert_eq!(vm.run(8).unwrap().retired, 8);
    assert_eq!(&vm.state().x[8..16], &values);

    let codec = CpuStateCodec::new("cpu0", saved.clone());
    let mut payload = vec![];
    codec.save_to(&mut payload).unwrap();
    assert_eq!(codec.state_version(), 3);
    assert_eq!(payload.len(), 1072);
    assert_eq!(
        &payload[1008..],
        values.map(u64::to_le_bytes).as_flattened()
    );
    for version in [3u32, 2, 1] {
        if version == 2 {
            payload.truncate(1008);
        }
        if version == 1 {
            payload.drain(792..800);
        }
        payload[..4].copy_from_slice(&version.to_le_bytes());
        let original = codec.take().unwrap();
        for bad in [0, version + 1, 4] {
            assert!(codec.load_from(bad, &mut payload.as_slice()).is_err());
        }
        for len in [0, 4, payload.len() - 1] {
            assert!(codec.load_from(version, &mut &payload[..len]).is_err());
        }
        payload.push(1);
        assert!(codec.load_from(version, &mut payload.as_slice()).is_err());
        payload.pop();
        assert_eq!(codec.take().unwrap(), original);
        codec.load_from(version, &mut payload.as_slice()).unwrap();
        let mut expected = saved.clone();
        if version < 3 {
            expected.system_state = SystemState::default();
        }
        if version == 1 {
            expected.fpcr = 0;
            expected.fpsr = 0;
        }
        assert_eq!(codec.take().unwrap(), expected);
    }
}

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
#[test]
fn compiled_page_reentry_after_interpreted_stores() {
    use fyrun_jit::Tier1JitEngine;
    // MOV X6,#1; B writer. Do not use replace_state or platform_mut
    // between warmup and re-entry. Either would mask a missed invalidation.
    const OLD: u32 = 0xd280_0026;
    const NEW: u32 = 0xd280_0c66;
    const BR: u32 = 0x1400_03ff;
    for (name, stores) in [
        ("ST1", &[0x4c9f_7020][..]),
        ("ST1 cross page", &[0x4c9f_7020]),
        ("DC ZVA", &[0xd50b_7424]),
        ("STXR", &[0xc85f_7c80, 0xc805_7c82]),
        ("STXP", &[0xc87f_0480, 0xc825_0c82]),
        ("CASP", &[0x4820_7c82]),
    ] {
        let m = build_machine(TEST_RAM_MIB, 1);
        let mut cpu = m.initial_cpu_state();
        cpu.sys.cpacr_el1 = 3 << 20;
        cpu.x[0] = u64::from(OLD) | u64::from(BR) << 32;
        cpu.x[2] = u64::from(NEW) | u64::from(BR) << 32;
        cpu.x[4] = ENTRY_PA;
        cpu.x[5] = 99;
        if name.starts_with("ST1") {
            let cross = name.ends_with("page");
            cpu.x[1] = ENTRY_PA - if cross { 8 } else { 0 };
            cpu.v[0] = u128::from(cpu.x[2]) << if cross { 64 } else { 0 };
        }
        write_words(m.memory(), ENTRY_PA, &[OLD, BR]);
        let mut writer = stores.to_vec();
        writer.push(0x17ff_fc00 - stores.len() as u32);
        write_words(m.memory(), ENTRY_PA + 4096, &writer);
        let mut jit = Tier1JitEngine::with_arena(m.config().exec_config, m, 0, 1 << 20).unwrap();
        jit.replace_state(cpu).unwrap();
        assert_eq!(jit.run(1).unwrap().retired, 1);
        assert_eq!(jit.run(1).unwrap().retired, 1);
        assert_eq!(jit.state().x[6], 1);
        assert_eq!(jit.stats().native_retired, 2);
        let before = jit.stats();
        assert_eq!(
            jit.run(writer.len() as u64).unwrap().retired,
            writer.len() as u64,
            "{name}"
        );
        assert_eq!(jit.state().pc, ENTRY_PA, "{name}");
        assert!(jit.stats().slow_steps > before.slow_steps, "{name}");
        assert!(
            jit.stats().fast_invalidations > before.fast_invalidations,
            "{name}"
        );
        let compiled = jit.stats().compiled_blocks;
        let result = jit.run(1).unwrap();
        if name == "DC ZVA" {
            // The zero instruction is UDF #0. The old MOV/B must not run.
            assert_eq!(result.retired, 0);
            assert_eq!(jit.state().sys.elr_el1, ENTRY_PA);
        } else {
            assert_eq!(jit.state().x[6], 99, "{name}");
            assert_eq!(jit.state().pc, ENTRY_PA + 4);
        }
        assert!(jit.stats().compiled_blocks > compiled, "{name}");
    }
}
