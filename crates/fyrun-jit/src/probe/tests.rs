use super::*;
use crate::SharedCodeCache;
use fyrun_arm64::{Interpreter, TranslationMode};
use fyrun_machine_arm64::{Arm64Machine, Arm64MachineConfig, platform::RAM_BASE};
use fyrun_types::{Gpa, GuestMemory};
use std::sync::Arc;

#[test]
fn cache_probes_reuse_smp_code_without_breaking_reservations() -> Result<(), VmmError> {
    let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20).with_vcpus(2))?;
    let mut cpu = m.initial_cpu_state();
    let pc = cpu.pc;
    let data = pc + 0x8000;
    (cpu.x[1], cpu.x[30]) = (data, pc + 4);
    // Warm the translation, then repeat IVAC, CVAC, CVAU, CIVAC, IVAU, RET.
    let words = [
        0xf940_0020u32,
        0xd508_7621,
        0xd50b_7a21,
        0xd50b_7b21,
        0xd50b_7e21,
        0xd50b_7521,
        0xd65f_03c0,
    ];
    m.memory()
        .write_gpa(Gpa(pc), words.map(u32::to_le_bytes).as_flattened())?;
    let mut jit = Tier1JitEngine::new_shared(
        m.config().exec_config,
        m.vcpu_platform(0)?,
        0,
        Arc::new(SharedCodeCache::new(1 << 20)?),
    )?;
    jit.enable_telemetry();
    jit.replace_state(cpu)?;
    assert_eq!(jit.run(1)?.retired, 1);
    assert_eq!(jit.run(6)?.retired, 6);
    let warm = jit.stats();
    assert_eq!((warm.slow_steps, warm.smp_guarded_entries), (1, 0));
    m.monitor()
        .record_with::<VmmError>(1, data, 8, || Ok(0))??;
    assert_eq!(jit.run(6)?.retired, 6);
    let guarded = jit.stats();
    assert_eq!(guarded.smp_guarded_entries, 1);
    assert_eq!(guarded.compiled_blocks, warm.compiled_blocks);
    assert_eq!(guarded.slow_steps, warm.slow_steps);
    assert_eq!(m.tlbi_broadcast_hub().ic_epoch(), 0);
    assert_eq!(m.monitor().excl_reservations(), 1);
    m.monitor().clear_vcpu(1)
}

#[test]
fn smp_reuses_only_store_independent_unlinked_paths() -> Result<(), VmmError> {
    let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20).with_vcpus(2))?;
    let mut cpu = m.initial_cpu_state();
    let pc = cpu.pc;
    cpu.x[1] = RAM_BASE + 0x8000;
    cpu.x[30] = pc;
    // Only the unlinked computations and loads can be shared.
    let words = [
        0x9100_0400u32,
        0xd65f_03c0,
        0x9100_0400,
        0x17ff_ffff,
        0xf900_0020,
        0xd65f_03c0,
        0x4d40_8420, // LD1 {v0.d}[1], [x1]
        0xd65f_03c0,
        0x4d40_c020, // LD1R {v0.16b}, [x1]
        0xd65f_03c0,
        0x4d00_8420, // ST1 {v0.d}[1], [x1]
        0xd65f_03c0,
        0x4c00_8020, // ST2 {v0.16b, v1.16b}, [x1]
        0xd65f_03c0,
    ];
    cpu.sys.cpacr_el1 = 3 << 20;
    m.memory()
        .write_gpa(Gpa(pc), words.map(u32::to_le_bytes).as_flattened())?;
    let mut jit = Tier1JitEngine::new(m.config().exec_config, m.vcpu_platform(0)?, 0)?;
    jit.replace_state(cpu)?;
    for offset in [0, 8, 16, 24, 32, 40, 48] {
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
        let shared = matches!(offset, 0 | 24 | 32);
        assert_eq!(
            jit.stats().compiled_blocks - before,
            u64::from(!shared),
            "offset={offset}"
        );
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

#[test]
fn guarded_calls_observe_peer_ic_and_tlbi_during_exclusive_loops() -> Result<(), VmmError> {
    for shared in [false, true] {
        let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20).with_vcpus(2))?;
        let pc = m.initial_cpu_state().pc;
        let (callee, exclusive, patch) = (pc + 0x8000, pc + 0x1_0000, pc + 0x1_8000);
        let (data, counter) = (pc + 0x2_0000, pc + 0x2_0080);
        let write = |pa, words: &[u32]| {
            let bytes: Vec<_> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
            m.memory().write_gpa(Gpa(pa), &bytes)
        };
        let read = |pa| -> Result<u64, VmmError> {
            let mut bytes = [0; 8];
            m.memory().read_gpa(Gpa(pa), &mut bytes)?;
            Ok(u64::from_le_bytes(bytes))
        };
        let add = |n: u32| 0x9100_0000 | (n << 10);
        write(pc, &[0xd63f_0120, 0x17ff_ffff])?; // BLR X9; B -4
        for offset in [0, 0x100] {
            write(callee + offset, &[add(1), 0xf900_0020, 0xd65f_03c0])?; // ADD; STR; RET
        }
        // Alternate an exclusive head and an ordinary head through indirect branches.
        write(exclusive, &[0xc85f_7c20, 0xd61f_0140])?; // LDXR X0,[X1]; BR X10
        write(
            exclusive + 8,
            &[
                0x9100_0402,
                0xc803_7c22,
                0x8b03_0084,
                0xd61f_0160, // ADD; STXR; ADD failures; BR X11
            ],
        )?;
        // STR W5,[X6]; DC CVAU; DSB; IC IVAU; DSB; TLBI VAE1IS X7; DSB; ISB.
        // Target another VA with TLBI so it cannot hide a missed code eviction.
        write(
            patch,
            &[
                0xb900_00c5,
                0xd50b_7b26,
                0xd503_3b9f,
                0xd50b_7526,
                0xd503_3b9f,
                0xd508_8327,
                0xd503_3b9f,
                0xd503_3fdf,
            ],
        )?;
        let cache = Arc::new(SharedCodeCache::new(1 << 20)?);
        let make = |id, entry, addr| {
            let cfg = m.config().exec_config;
            let plat = m.vcpu_platform(id)?;
            let mut jit = if shared {
                Tier1JitEngine::new_shared(cfg, plat, id, cache.clone())?
            } else {
                Tier1JitEngine::with_arena(cfg, plat, id, 1 << 20)?
            };
            let mut cpu = m.initial_cpu_state();
            (cpu.pc, cpu.x[0], cpu.x[1], cpu.x[4]) = (entry, 0, addr, 0);
            (cpu.x[6], cpu.x[7], cpu.x[9]) = (callee, patch >> 12, callee);
            (cpu.x[10], cpu.x[11]) = (exclusive + 8, exclusive);
            jit.replace_state(cpu)?;
            jit.enable_telemetry();
            Ok::<_, VmmError>(jit)
        };
        let mut reader = make(0, pc, data)?;
        let mut writer = make(1, exclusive, counter)?;
        // Keep both CPUs guarded even between STXR and the next LDXR.
        m.monitor()
            .record_with::<VmmError>(0, data + 256, 8, || Ok(0))??;
        assert_eq!(reader.run(50)?.retired, 50);
        let mut expected = 10;
        for round in 0..32 {
            // The previous IC may have invalidated both sets of branch targets.
            assert_eq!(writer.run(6 * 10)?.retired, 6 * 10);
            let delta = if round % 2 == 0 { 7 } else { 1 };
            // Execute another function on the same page while the peer modifies
            // the first one. Neither changing X9 nor resuming clears the IBTC.
            reader.vm.native_entry().cpu.x[9] = callee + 0x100;
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|scope| -> Result<(), VmmError> {
                let peer = scope.spawn(|| -> Result<(), VmmError> {
                    start.wait();
                    let before = writer.stats();
                    assert_eq!(writer.run(6 * 128)?.retired, 6 * 128);
                    assert_eq!(
                        writer.stats().smp_guarded_entries - before.smp_guarded_entries,
                        1
                    );
                    assert_eq!(writer.state().x[4], 0);
                    let cpu = writer.vm.native_entry().cpu;
                    (cpu.pc, cpu.x[5]) = (patch, u64::from(add(delta)));
                    assert_eq!(writer.run(8)?.retired, 8);
                    writer.vm.native_entry().cpu.pc = exclusive;
                    Ok(())
                });
                start.wait();
                assert_eq!(reader.run(5 * 512)?.retired, 5 * 512);
                peer.join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })?;
            expected += 512;
            assert_eq!(reader.state().x[0], expected);
            assert_eq!(read(counter)?, (round + 1) * (10 + 128));
            reader.vm.native_entry().cpu.x[9] = callee;
            assert_eq!(reader.run(5)?.retired, 5);
            expected += u64::from(delta);
            assert_eq!(reader.state().x[0], expected);
            assert_eq!(read(data)?, expected);
        }
        assert_eq!(
            reader.stats().native_entries,
            reader.stats().smp_guarded_entries
        );
        assert!(reader.stats().chained_transitions > 32 * 1000);
        assert_eq!(m.tlbi_broadcast_hub().ic_epoch(), 32);
        m.monitor().clear_vcpu(0)?;
    }
    Ok(())
}
