use super::*;
use crate::{compile::compile, tlb::Layout};

#[test]
fn private_miss_recycles_arena_and_evicts_only_the_code_page() -> Result<(), VmmError> {
    use crate::Tier1JitEngine;
    use crate::tlb::{READ, Slot, WRITE};
    use fyrun_arm64::{Interpreter, TranslationMode};
    use fyrun_machine_arm64::{Arm64Machine, Arm64MachineConfig, platform::RAM_BASE};
    use fyrun_types::{Gpa, GuestMemory};

    let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20))?;
    let mut cpu = m.initial_cpu_state();
    let data = cpu.pc + 0x10_000;
    cpu.x[1] = data;
    m.memory().write_gpa(Gpa(data), &42u64.to_le_bytes())?;
    // B +4096 at the first page, then LDR X3,[X1]; ADD X0,X0,#1.
    m.memory()
        .write_gpa(Gpa(cpu.pc), &0x1400_0400u32.to_le_bytes())?;
    let pc = cpu.pc + 4096;
    let words = [0xf940_0023u32, 0x9100_0400];
    m.memory()
        .write_gpa(Gpa(pc), words.map(u32::to_le_bytes).as_flattened())?;

    let config = m.config().exec_config;
    let mut jit = Tier1JitEngine::with_arena(config, m.vcpu_platform(0)?, 0, 4096)?;
    let mut reference = Interpreter::new(config, TranslationMode::SoftTlb, m.vcpu_platform(0)?, 0)?;
    jit.replace_state(cpu.clone())?;
    reference.replace_state(cpu)?;
    assert_eq!(jit.run(1)?.retired, reference.run(1)?.retired);
    assert_eq!(jit.state().pc, pc);

    let CodeCache::Private(cache) = &mut jit.cache else {
        unreachable!()
    };
    let epoch = cache.epoch;
    // Simulate a full arena after warming the RAM binding and a native jump target.
    cache.cold_used = cache.hot_used;
    let layout = jit.layout();
    for page in [pc, data] {
        let slot = Slot {
            tag: page,
            mask: !4095,
            pa: page,
            flags: READ | WRITE,
            asid: 0,
        };
        assert!(jit.fast.active_tlb_mut().install(layout, slot));
    }
    assert_eq!(jit.fast.active_tlb().entry(layout.slot_base(pc)).wr_tag, pc);

    assert_eq!(jit.run(2)?.retired, reference.run(2)?.retired);
    assert_eq!(jit.state().pc, reference.state().pc);
    assert_eq!(jit.state().x, reference.state().x);
    assert_eq!(jit.cache.read()?.epoch, epoch.wrapping_add(1));
    assert_eq!(
        (
            jit.stats().compiled_blocks,
            jit.stats().arena_resets,
            jit.stats().slow_steps
        ),
        (2, 1, 0)
    );
    assert_eq!(
        jit.fast.active_tlb().entry(layout.slot_base(pc)).wr_tag,
        u64::MAX
    );
    assert_eq!(
        jit.fast.active_tlb().entry(layout.slot_base(data)).wr_tag,
        data
    );
    Ok(())
}

fn key(pc: u64, layout: Layout) -> Key {
    let (context, _) = crate::lower::sys::make_exec_ctx(
        &fyrun_arm64::CpuState::default(),
        layout,
        fyrun_arm64::PauthPolicy::NullCompat,
        false,
        crate::CntvctFastPath::Slow,
        false,
        false,
        false,
        (false, false, false, false),
    );
    Key {
        pc,
        physical_page: pc & !4095,
        context,
        epoch: 0,
        limit: 64,
        baseline: false,
        probe: false,
    }
}

#[test]
fn exact_fill_rejects_one_more_block_then_resets() -> Result<(), VmmError> {
    let layout = Layout::new(&fyrun_arm64::CpuState::default(), 1024);
    let mut cache = Cache::new(4096)?;
    let policy = fyrun_arm64::PauthPolicy::NullCompat;
    let compile_one = || compile(0, &[0x1400_0400], layout, policy, false, Default::default());
    let mut block = compile_one()?;
    assert_eq!(block.code.ibtc_miss_sites.len(), 3);
    // Pad only the unreachable end of the final cold stub to exact capacity.
    block.code.bytes.resize(cache.capacity(), 0x90);
    assert!(cache.fits(block.code.bytes.len()));
    cache.publish(key(0, layout), &mut block)?;
    assert_eq!(cache.hot_used, cache.cold_used);
    assert!(!cache.fits(1));
    assert!(cache.publish(key(0, layout), &mut compile_one()?).is_err());
    let mut stats = crate::JitStats::default();
    cache.reset(&mut stats);
    assert_eq!(
        (cache.hot_used, cache.cold_used),
        (cache.stub_end, cache.arena.len())
    );
    assert_eq!(stats.cache_flushes, 1);
    assert!(cache.lookup(key(0, layout)).is_none());
    let (entry, _) = cache.publish(
        Key {
            epoch: cache.epoch,
            ..key(0, layout)
        },
        &mut compile_one()?,
    )?;
    assert_eq!(entry.body, cache.stub_end);
    Ok(())
}

#[test]
fn shared_leave_relocations_in_both_sections() -> Result<(), VmmError> {
    let mut cache = Cache::new(4096)?;
    let mut block = Block::default();
    block.code.shared_leave = true;
    block.code.leave();
    block.hot_len = block.code.label();
    block.code.leave();
    assert_eq!(block.code.leave_sites.len(), 2);
    let layout = Layout::new(&fyrun_arm64::CpuState::default(), 1024);
    cache.publish(key(0, layout), &mut block)?;
    let code = block.code;
    for (&Rel32(site), start) in code
        .leave_sites
        .iter()
        .zip([cache.stub_end, cache.cold_used])
    {
        assert_eq!(code.bytes[site - 1], 0xe9);
        let delta = Rel32(start + 1).displacement(cache.shared_leave)?;
        assert_eq!(code.bytes[site..site + 4], delta);
    }
    Ok(())
}

#[test]
fn call_stack_layout() -> Result<(), VmmError> {
    let layout = Layout::new(&fyrun_arm64::CpuState::default(), 1024);
    let mut cache = Cache::new(4096)?;
    let mut hot = 0;
    let mut total = 0;
    for (pc, words) in [
        (0, &[0xd100_43ff, 0x9100_0400, 0x1400_0006][..]), // SUB SP, ADD X0, B
        (32, &[0xf900_03e0, 0xd63f_0120]),                 // STR X0,[SP], BLR X9
        (4096, &[0xf940_03e0, 0x9100_0800, 0xd65f_03c0]),  // LDR, ADD, RET
        (40, &[0x9100_43ff, 0x17ff_fff5]),                 // ADD SP, B
    ] {
        let policy = fyrun_arm64::PauthPolicy::NullCompat;
        let mut block = compile(pc, words, layout, policy, false, Default::default())?;
        assert_eq!(block.lowered_insns as usize, words.len());
        assert!(block.hot_len < block.code.bytes.len());
        let code = &block.code;
        for (site, target) in &code.cold_sites {
            if site.0 < block.hot_len {
                assert!(site.0 + 4 <= block.hot_len && *target >= block.hot_len);
            } else {
                assert!(site.0 + 4 <= code.bytes.len() && *target < code.bytes.len());
            }
        }
        assert!(!code.pc_leave_sites.is_empty());
        assert!(
            code.pc_leave_sites
                .iter()
                .all(|(s, _)| s.0 >= block.hot_len)
        );
        assert_eq!(
            block.code.ibtc_miss_sites.len(),
            if pc == 32 || pc == 4096 { 3 } else { 0 }
        );
        let start = cache.hot_used;
        hot += block.hot_len;
        total += block.code.bytes.len();
        let (entry, _) = cache.publish(key(pc, layout), &mut block)?;
        assert_eq!(entry.body, start);
        assert_eq!(cache.hot_used, cache.stub_end + hot);
        assert_eq!(cache.cold_used, cache.arena.len() - (total - hot));
    }
    println!("call-stack hot={hot} total={total}");
    Ok(())
}

#[test]
fn fxhash_distinguishes_key_variations_and_pages() {
    use std::hash::{BuildHasher, Hasher};
    let bh = cache_hash::FxBuildHasher::default();
    let layout = Layout::new(&fyrun_arm64::CpuState::default(), 1024);
    let base = key(0x4000_0000, layout);
    let tweaks: [fn(&mut Key); 17] = [
        |k| k.pc += 4,
        |k| k.physical_page += 4096,
        |k| k.epoch += 1,
        |k| k.limit = 16,
        |k| k.baseline = true,
        |k| k.probe = true,
        |k| k.context.el ^= 1,
        |k| k.context.mmu ^= true,
        |k| k.context.layout.lower = 14,
        |k| k.context.layout.check_sp ^= true,
        |k| k.context.policy ^= 1,
        |k| k.context.smp ^= true,
        |k| k.context.pan ^= true,
        |k| k.context.uao ^= true,
        |k| k.context.watch ^= true,
        |k| k.context.mode.lockfree_smp_store ^= true,
        |k| k.context.mode.check_irq ^= true,
    ];
    let mut seen = FxSet::default();
    let (mut low, mut high) = (FxSet::default(), FxSet::default());
    for f in [None].into_iter().chain(tweaks.into_iter().map(Some)) {
        let mut k = base;
        if let Some(f) = f {
            f(&mut k);
        }
        let h = bh.hash_one(k);
        assert!(seen.insert(h));
        low.insert(h & 63);
        high.insert(h >> 57);
    }
    assert!(low.len() >= 9 && high.len() >= 9);

    let (mut pages, mut plow) = (FxSet::default(), FxSet::default());
    for i in 0..64u64 {
        let h = bh.hash_one(0x4000_0000 + (i << 12));
        assert!(pages.insert(h));
        plow.insert(h & 63);
    }
    assert!(plow.len() >= 32);

    let bytes = b"0123456789abcdef!";
    let mut slice_hashes = FxSet::default();
    for n in 0..=bytes.len() {
        let mut h = bh.build_hasher();
        h.write(&bytes[..n]);
        assert!(slice_hashes.insert(h.finish()));
    }
}
