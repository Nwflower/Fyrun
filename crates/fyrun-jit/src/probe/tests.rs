use super::*;
use crate::SharedCodeCache;
use fyrun_arm64::{Interpreter, TranslationMode};
use fyrun_machine_arm64::{Arm64Machine, Arm64MachineConfig, platform::RAM_BASE};
use fyrun_types::{Gpa, GuestMemory};
use std::sync::Arc;

#[test]
fn smp_reuses_only_store_independent_unlinked_paths() -> Result<(), VmmError> {
    let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20).with_vcpus(2))?;
    let mut cpu = m.initial_cpu_state();
    let pc = cpu.pc;
    cpu.x[1] = RAM_BASE + 0x8000;
    cpu.x[30] = pc;
    // ADD; RET, ADD; B back, STR; RET. Only the first path can be shared.
    let words = [
        0x9100_0400u32,
        0xd65f_03c0,
        0x9100_0400,
        0x17ff_ffff,
        0xf900_0020,
        0xd65f_03c0,
    ];
    m.memory()
        .write_gpa(Gpa(pc), words.map(u32::to_le_bytes).as_flattened())?;
    let mut jit = Tier1JitEngine::new(m.config().exec_config, m.vcpu_platform(0)?, 0)?;
    jit.replace_state(cpu)?;
    for offset in [0, 8, 16] {
        jit.vm.native_entry().cpu.pc = pc + offset;
        assert_eq!(jit.run(2)?.retired, 2);
        let before = jit.stats().compiled_blocks;
        assert!(
            m.monitor()
                .record_with::<VmmError>(1, RAM_BASE + 0x9000, 8, || Ok(0))?
                .is_ok()
        );
        jit.vm.native_entry().cpu.pc = pc + offset;
        assert_eq!(jit.run(2)?.retired, 2);
        m.monitor().clear_vcpu(1)?;
        assert_eq!(jit.stats().compiled_blocks - before, u64::from(offset != 0));
    }
    Ok(())
}

#[test]
fn shared_prefix_preserves_flags_loads_and_peer_invalidation() -> Result<(), VmmError> {
    let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20))?;
    let mut cpu = m.initial_cpu_state();
    let pc = cpu.pc;
    cpu.x[1] = RAM_BASE + 0x8000;
    cpu.x[0] = 1;
    // SUBS; ADC; LDR; ADD; LDR; ADDS; CSEL; B back
    let words = [
        0xf100_0400u32,
        0x9a1f_03e2,
        0xf940_0023,
        0x9100_0463,
        0xf940_0424,
        0xb100_0484,
        0x9a84_0065,
        0x17ff_fff9,
    ];
    m.memory()
        .write_gpa(Gpa(pc), words.map(u32::to_le_bytes).as_flattened())?;
    let cfg = m.config().exec_config;
    let shared = Arc::new(SharedCodeCache::new(65536)?);
    let make = || Tier1JitEngine::new_shared(cfg, m.vcpu_platform(0)?, 0, shared.clone());
    let (mut jit, mut peer) = (make()?, make()?);
    let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, m.vcpu_platform(0)?, 0)?;
    jit.replace_state(cpu.clone())?;
    peer.replace_state(cpu.clone())?;
    vm.replace_state(cpu)?;
    for budget in [1, 2, 3, 7, 4, 1, 5, 6, 2] {
        jit.vm.native_entry().cpu.pc = pc;
        vm.native_entry().cpu.pc = pc;
        assert_eq!(jit.run(budget)?, vm.run(budget)?);
        assert_eq!(jit.state(), vm.state());
    }
    assert_eq!(jit.stats().compiled_blocks, 2);
    assert_eq!(peer.run(2)?.retired, 2);
    assert_eq!(peer.stats().compiled_blocks, 0);
    assert!(peer.evict_code_granule(pc, true));
    assert!(peer.evict_code_granule(pc, false));
    assert!(!peer.evict_code_granule(pc, false));
    m.memory()
        .write_gpa(Gpa(pc), &0x9100_1c00u32.to_le_bytes())?;
    jit.vm.native_entry().cpu.pc = pc;
    let old = jit.state().x[0];
    assert_eq!(jit.run(1)?.retired, 1);
    assert_eq!(jit.state().x[0], old.wrapping_add(7));
    assert_eq!(jit.stats().compiled_blocks, 3);
    Ok(())
}
