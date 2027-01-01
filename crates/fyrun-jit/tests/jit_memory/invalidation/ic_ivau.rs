use super::*;

const IC_XZR: u32 = 0xd50b_753f;

/// A 256-line `IC IVAU` on an uncompiled 16 KiB page causes 0 flushes & 0 extra invalidations.
#[test]
fn ic_ivau_256_lines_uncompiled_page_skips_all_flushes() {
    for (el, ap, warm_load) in [(1, 0, false), (0, 1, false), (1, 2, true), (0, 3, true)] {
        let (mut b, mut s) = mapped_16k(0x60000);
        // Use a tagged operand with mixed 16 KiB TTBR0 and 4 KiB TTBR1 layouts.
        s.sys.tcr_el1 = (s.sys.tcr_el1 & !(3 << 30)) | (2 << 30) | (1 << 37);
        (s.pstate.el, s.pstate.spsel) = (el, el == 1);
        let user = u64::from(el == 0) << 6;
        pte(&mut b, 0xc000, 0x20000, 0x20407 | user);
        pte(&mut b, 0xc000, 0x24000, 0x34407 | user);
        pte(&mut b, 0xc000, 0x28000, 0x38407 | (ap << 6));
        put_u64(&mut b, 0x34000, 0x1234_5678_9abc_def0);
        put_words(
            &mut b,
            0x20000,
            &[
                LDR6,
                if warm_load { 0xf940_0027 } else { LDR6 },
                IC_X1,
                0x9101_0021,
                0xf100_0442,
            ],
        );
        put_words(&mut b, 0x20014, &[0x54ff_ffa1, DSB, ISB, LDR6]);
        (s.x[1], s.x[2], s.x[4]) = (0xab00_0000_0002_8000, 256, 0x24000);
        let (_, mut jit, mut vm) = make_pair(b, &s);
        assert_eq!(vm.run(2).unwrap(), jit.run(2).unwrap());
        assert_eq!(vm.state(), jit.state());
        let before_ic = jit.stats().slow_steps;
        assert_eq!(vm.run(1).unwrap(), jit.run(1).unwrap());
        assert_eq!(vm.state(), jit.state());
        assert_eq!(jit.stats().slow_steps - before_ic, u64::from(!warm_load));
        let hot = jit.stats();
        assert_eq!(vm.run(256 * 4 + 2).unwrap(), jit.run(256 * 4 + 2).unwrap());
        assert_eq!(vm.state(), jit.state());
        assert_eq!(vm.platform().ram, jit.platform().to_bytes());
        assert_eq!(
            (jit.state().x[6], jit.state().pc),
            (0x1234_5678_9abc_def0, 0x20024)
        );
        assert_eq!(jit.stats().slow_steps, hot.slow_steps, "EL{el}, AP={ap}");
        assert_eq!(
            (jit.stats().cache_flushes, jit.stats().fast_invalidations),
            (0, 1)
        );
    }
}

/// A 256-line `IC IVAU` on a compiled 16 KiB page evicts once on line 0; lines 1..255 are no-ops.
#[test]
fn ic_ivau_256_lines_compiled_16k_page_evicts_granule_once() {
    let (mut b, mut s) = mapped_16k(0x60000);
    pte(&mut b, 0xc000, 0x24000, 0x34407);
    pte(&mut b, 0xc000, 0x28000, 0x38407);
    put_words(&mut b, 0x34000, &[ADD1, RET]);
    put_words(&mut b, 0x38000, &[ADD10, RET]);
    put_words(
        &mut b,
        0x20000,
        &[0xf940_0026, BLR9, BLR10, IC_X1, 0x9101_0021, 0xf100_0442],
    );
    put_words(&mut b, 0x20018, &[0x54ff_ffa1, DSB, ISB, BLR10, BLR9]);
    (s.x[1], s.x[2], s.x[9], s.x[10]) = (0x24000, 256, 0x24000, 0x28000);
    let (mut lease, mut jit, mut vm) = make_pair(b, &s);
    // Seed a clean read tag before the first execution publishes the code page.
    assert_eq!(vm.run(7).unwrap(), jit.run(7).unwrap());
    assert_eq!((jit.state().x[0], jit.stats().cache_flushes), (11, 0));
    let patch = ADD7.to_le_bytes();
    vm.platform_mut().ram[0x34000..0x34004].copy_from_slice(&patch);
    lease.write(Gpa(0x34000), &patch).unwrap();
    let slow = jit.stats().slow_steps;
    assert_eq!(vm.run(1).unwrap(), jit.run(1).unwrap());
    assert_eq!(vm.state(), jit.state());
    assert_eq!(jit.stats().slow_steps, slow + 1);
    assert_eq!(jit.stats().cache_flushes, 1);
    assert_eq!(vm.run(1025).unwrap(), jit.run(1025).unwrap());
    let c0 = jit.stats().compiled_blocks;
    assert_eq!(vm.run(3).unwrap(), jit.run(3).unwrap());
    assert_eq!(
        (jit.state().x[0], jit.stats().compiled_blocks),
        (21, c0 + 1)
    );
    assert_eq!(vm.run(3).unwrap(), jit.run(3).unwrap());
    assert_eq!((jit.state(), jit.state().x[0]), (vm.state(), 28));
    assert_eq!(
        (jit.stats().compiled_blocks, jit.stats().cache_flushes),
        (c0 + 3, 1)
    );
}

#[test]
fn ic_ivau_preserves_data_abort_syndrome_and_live_flags() {
    for (target, pan, rt, far, dfsc) in [
        (0x28000, false, 1, 0x28000, 7),
        (0x24000, true, 1, 0x24000, 15),
        (0x24000, false, 31, 0, 7),
    ] {
        let (mut b, mut s) = mapped_16k(0x60000);
        pte(&mut b, 0xc000, 0x24000, 0x34447); // EL0-accessible page.
        s.sys.vbar_el1 = 0x20000;
        s.x[1] = target;
        s.x[4] = 0x24000;
        s.sp_el1 = 0x24000;
        let setup = if pan { 0xd500_419f } else { 0xd503_201f };
        // Warm the readable mapping, optionally set PAN, then leave NZCV live at the IC.
        put_words(
            &mut b,
            0x20000,
            &[LDR6, setup, 0xf100_041f, 0xd50b_7520 | rt],
        );
        let (_, mut jit, mut vm) = make_pair(b, &s);
        assert_eq!(vm.run(2).unwrap(), jit.run(2).unwrap());
        let slow = jit.stats().slow_steps;
        assert_eq!(vm.run(2).unwrap(), jit.run(2).unwrap());
        assert_eq!(vm.state(), jit.state());
        let sys = &jit.state().sys;
        assert_eq!(
            (
                sys.esr_el1 >> 26,
                sys.esr_el1 & 63,
                sys.far_el1,
                sys.elr_el1
            ),
            (0x25, dfsc, far, 0x2000c)
        );
        assert_eq!(jit.stats().slow_steps, slow + 1);
    }
}

#[test]
fn ic_ivau_consumes_dirty_code_after_guest_write() {
    let (mut b, mut s) = mapped_16k(0x60000);
    pte(&mut b, 0xc000, 0x24000, 0x34407);
    put_words(&mut b, 0x34000, &[ADD1, RET]);
    // Refill the read tag after STR has write-evicted the code.
    put_words(
        &mut b,
        0x20000,
        &[BLR9, 0xb900_0025, 0xf940_0026, IC_X1, ISB, BLR9],
    );
    (s.x[1], s.x[5], s.x[9]) = (0x24000, ADD7.into(), 0x24000);
    let (_, mut jit, mut vm) = make_pair(b, &s);
    assert_eq!(vm.run(3).unwrap(), jit.run(3).unwrap());
    assert_eq!((jit.state().x[0], jit.stats().cache_flushes), (1, 0));
    assert_eq!(vm.run(2).unwrap(), jit.run(2).unwrap());
    let before_ic = jit.stats();
    assert_eq!(before_ic.cache_flushes, 1);
    assert_eq!(vm.run(1).unwrap(), jit.run(1).unwrap());
    assert_eq!(jit.stats().slow_steps, before_ic.slow_steps + 1);
    assert_eq!(jit.stats().cache_flushes, 2);
    assert_eq!(vm.run(4).unwrap(), jit.run(4).unwrap());
    assert_eq!((jit.state(), jit.state().x[0]), (vm.state(), 8));
    assert_eq!(vm.platform().ram, jit.platform().to_bytes());
}

#[test]
fn ic_ivau_consumes_shared_dirty_tail_published_between_entries() {
    let mut b = Bus::new(0x60000);
    let (driver, target) = (0x20000, 0x34000);
    put_words(&mut b, driver, &[LDR6, IC_X1]);
    put_words(&mut b, target, &[ADD1, 0xb900_0025]);
    let lease = LeaseBus::from_bus(&b);
    let cfg = default_macos_config();
    let cache = Arc::new(SharedCodeCache::new(1 << 20).unwrap());
    let mut reader = Tier1JitEngine::new_shared(cfg, lease.clone(), 0, cache.clone()).unwrap();
    let mut writer = Tier1JitEngine::new_shared(cfg, lease, 0, cache).unwrap();
    let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, b, 0).unwrap();
    let mut s = cpu(driver as u64);
    (s.x[1], s.x[4], s.x[5]) = (target as u64, target as u64, ADD7.into());
    reader.replace_state(s.clone()).unwrap();
    vm.replace_state(s.clone()).unwrap();
    s.pc = target as u64;
    writer.replace_state(s).unwrap();
    assert_eq!(vm.run(1).unwrap(), reader.run(1).unwrap());
    // Publish the short-lived target and then write-evict it before reader entry.
    assert_eq!(writer.run(1).unwrap().retired, 1);
    assert_eq!(writer.run(1).unwrap().retired, 1);
    assert_eq!(writer.stats().cache_flushes, 1);
    put_words(vm.platform_mut(), target, &[ADD7]);
    let slow = reader.stats().slow_steps;
    assert_eq!(vm.run(1).unwrap(), reader.run(1).unwrap());
    assert_eq!(vm.state(), reader.state());
    assert_eq!(reader.stats().slow_steps, slow + 1);
    assert_eq!(reader.stats().cache_flushes, 1);
}

#[test]
fn ic_ivau_xzr_hits_readable_va_zero() {
    let (mut b, mut s) = mapped_16k(0x60000);
    s.sp_el1 = 0x28000; // Unmapped.
    pte(&mut b, 0xc000, 0, 0x34407);
    put_words(&mut b, 0x20000, &[IC_XZR, IC_XZR]);
    let jit = run_pair(&b, &s, &[2]);
    assert_eq!(jit.state().pc, 0x20008);
    assert_eq!(jit.stats().slow_steps, 1);
}

#[test]
fn smp_local_ic_ivau_slow_exits_and_broadcasts_with_a_warm_read_tag() {
    let (m_vm, m_jit) = (
        build_machine(TEST_RAM_MIB, 2),
        build_machine(TEST_RAM_MIB, 2),
    );
    for m in [&m_vm, &m_jit] {
        write_words(m.memory(), ENTRY_PA, &[LDR6, LDR6, IC_X1, IC_X1]);
    }
    let mut s = cpu(ENTRY_PA);
    (s.x[1], s.x[4]) = (DATA_PA, DATA_PA);
    let cfg = m_vm.config().exec_config;
    let mut vm = Interpreter::new(
        cfg,
        TranslationMode::SoftTlb,
        m_vm.vcpu_platform(0).unwrap(),
        0,
    )
    .unwrap();
    let mut jit =
        Tier1JitEngine::with_arena(cfg, m_jit.vcpu_platform(0).unwrap(), 0, 1 << 20).unwrap();
    vm.replace_state(s.clone()).unwrap();
    jit.replace_state(s).unwrap();
    assert_eq!(vm.run(2).unwrap(), jit.run(2).unwrap());
    assert_eq!(jit.stats().fast_hits, 1);
    let slow = jit.stats().slow_steps;
    assert_eq!(vm.run(2).unwrap(), jit.run(2).unwrap());
    assert_eq!(vm.state(), jit.state());
    assert_eq!(jit.stats().slow_steps, slow + 2);
    assert_eq!(m_vm.tlbi_broadcast_hub().ic_epoch(), 2);
    assert_eq!(m_jit.tlbi_broadcast_hub().ic_epoch(), 2);
}
