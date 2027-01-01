use super::*;
use crate::abi::ibtc_slot;
use crate::lower::sys::make_exec_ctx;
use fyrun_arm64::{CntvctFastPath, PauthPolicy};

fn smp_ctx(cpu: &CpuState, lockfree: bool) -> IbtcContext {
    make_exec_ctx(
        cpu,
        Layout::new(cpu, 64),
        PauthPolicy::NullCompat,
        true,
        CntvctFastPath::Slow,
        false,
        lockfree,
        false,
        (false, true, false, false),
    )
    .0
}

#[test]
fn lazy_growth_and_colliding_hints_survive_retag_and_reset() {
    let mut banks = FastTlbBanks::new(64);
    let mut cpu = CpuState::default();
    cpu.sys.sctlr_el1 = 1;
    cpu.sys.ttbr0_el1 = 1 << 48;
    banks.select(&cpu);
    assert_eq!(banks.sets.len(), 1);
    let mut switch = |banks: &mut FastTlbBanks, asid: u64, root| {
        let old = cpu.sys.ttbr0_el1;
        cpu.sys.ttbr0_el1 = (asid << 48) | root;
        banks.on_ttbr0_write(&cpu, old);
    };
    for i in 1..ASID_WAYS {
        switch(&mut banks, i as u64 + 1, 0);
        assert_eq!(banks.sets.len(), i + 1);
    }
    switch(&mut banks, 1, 0);
    switch(&mut banks, 65, 0);
    let find_asid = |b: &FastTlbBanks, asid: u16| {
        b.sets
            .iter()
            .position(|s| s.tag.is_some_and(|t| t.asid == asid))
    };
    assert_eq!(find_asid(&banks, 2), None);
    assert_eq!(find_asid(&banks, 65), Some(1));
    switch(&mut banks, 1, 0x4000);
    assert_eq!(banks.active_set, 0);
    assert_eq!(
        banks.sets[0].tag,
        Some(BankTag {
            asid: 1,
            ttbr0: (1 << 48) | 0x4000,
            ttbr1: 0,
        })
    );
    assert_eq!(banks.sets.iter().filter(|s| s.matches_asid(1)).count(), 1);
    assert_eq!(find_asid(&banks, 65), Some(1));
    banks.clear_all();
    assert!(banks.tag_hint.iter().all(|&h| h == u8::MAX));
    assert!(banks.sets.iter().all(|s| s.tag.is_none()));
    for i in 1..=ASID_WAYS {
        switch(&mut banks, i as u64, 0);
    }
    assert_eq!(banks.sets.len(), ASID_WAYS);
}

#[test]
fn targeted_invalidation_preserves_the_other_way_and_its_attributes() {
    let mut cpu = CpuState::default();
    cpu.sys.sctlr_el1 = 1;
    cpu.sys.ttbr0_el1 = 7 << 48;
    let ctx = smp_ctx(&cpu, true);
    let guarded = smp_ctx(&cpu, false);
    let a = 0x5000;
    let b = a + (1 << 34);
    assert_eq!(ibtc_slot(a), ibtc_slot(b));
    for pair in [[a, b], [b, a]] {
        let mut banks = FastTlbBanks::new(64);
        banks.select(&cpu);
        let fill = |banks: &mut FastTlbBanks, block| {
            banks.clear_all_ibtc();
            for pc in pair {
                banks.install_ibtc(ctx, pc, pc + 1, pc == a, block && pc == a);
                banks.install_guarded_ibtc(guarded, pc, pc + 2, pc == a, block && pc == a);
            }
        };
        let hits = |banks: &FastTlbBanks| {
            let active = [a, b].map(|pc| banks.active_ibtc_matches(pc, pc + 1));
            assert_eq!(
                active,
                [a, b].map(|pc| banks.guarded_ibtc_matches(pc, pc + 2))
            );
            active
        };
        fill(&mut banks, false);
        banks.invalidate_ibtc_pc(a);
        assert_eq!(hits(&banks), [false, true]);
        banks.install_ibtc(ctx, a, a + 1, true, false);
        banks.install_guarded_ibtc(guarded, a, a + 2, true, false);
        assert_eq!(hits(&banks), [true; 2]);

        fill(&mut banks, false);
        banks.invalidate_targeted(Invalidate::Asid, 8 << 48, &cpu);
        assert_eq!(hits(&banks), [true; 2]);
        banks.invalidate_targeted(Invalidate::Asid, 7 << 48, &cpu);
        assert_eq!(hits(&banks), [true, false]);

        fill(&mut banks, false);
        banks.invalidate_targeted(Invalidate::Va, (7 << 48) | (b >> 12), &cpu);
        assert_eq!(hits(&banks), [true, false]);

        fill(&mut banks, false);
        banks.invalidate_targeted(Invalidate::Va, (8 << 48) | (b >> 12), &cpu);
        assert_eq!(hits(&banks), [true; 2]);
        banks.invalidate_targeted(Invalidate::Va, (8 << 48) | (a >> 12), &cpu);
        assert_eq!(hits(&banks), [false, true]);
        banks.invalidate_targeted(Invalidate::AllAsidsVa, b >> 12, &cpu);
        assert_eq!(hits(&banks), [false; 2]);

        fill(&mut banks, true);
        banks.invalidate_targeted(Invalidate::AllAsidsVa, 0x123, &cpu);
        assert_eq!(hits(&banks), [false; 2]);
        assert!(banks.active_ibtc().iter().all(|e| e.target == 0));
        assert!(banks.guarded_ibtc().iter().all(|e| e.target == 0));
    }
}

#[test]
fn guarded_table_tracks_exact_context_and_resets_on_every_flush() {
    let mut banks = FastTlbBanks::new(64);
    let mut cpu = CpuState::default();
    cpu.sys.sctlr_el1 = 1;
    cpu.sys.ttbr0_el1 = 7 << 48;
    let mut ctx = smp_ctx(&cpu, false);
    let pc = 0x5000;
    let table = banks.guarded_ibtc().as_ptr();
    for (el, pan, watch, check_tlbi) in [
        (1, false, false, false),
        (1, true, false, false),
        (0, false, false, false),
        (0, false, true, false),
        (0, false, true, true),
    ] {
        (cpu.pstate.el, cpu.pan) = (el, pan);
        (ctx.el, ctx.pan, ctx.watch, ctx.mode.check_tlbi) = (el, pan, watch, check_tlbi);
        banks.select(&cpu);
        banks.sync_guarded_ibtc(ctx);
        assert_eq!(banks.guarded_ibtc().as_ptr(), table);
        assert!(!banks.guarded_ibtc_matches(pc, 1));
        assert!(
            banks.guarded_key == Some((banks.active_set, banks.active_bank, bank_tag(&cpu), ctx))
        );
        banks.install_guarded_ibtc(ctx, pc, 1, false, false);
        banks.sync_guarded_ibtc(ctx);
        assert!(banks.guarded_ibtc_matches(pc, 1));
    }

    for clear in [
        FastTlbBanks::clear_all_ibtc_ctx,
        FastTlbBanks::clear_all_ibtc,
        FastTlbBanks::clear_all,
    ] {
        banks.install_guarded_ibtc(ctx, pc, 1, false, false);
        clear(&mut banks);
        assert!(banks.guarded_key.is_none());
        assert!(!banks.guarded_ibtc_matches(pc, 1));
    }
    banks.install_guarded_ibtc(ctx, pc, 1, false, false);
    banks.invalidate_targeted(Invalidate::All, 0, &cpu);
    assert!(banks.guarded_key.is_none());
    assert!(!banks.guarded_ibtc_matches(pc, 1));
}

#[test]
fn guarded_table_cannot_survive_ttbr_retag_or_return_to_cached_set() {
    let mut banks = FastTlbBanks::new(64);
    let mut cpu = CpuState::default();
    let pc = 0x5000;
    let ctx = smp_ctx(&cpu, false);
    banks.install_guarded_ibtc(ctx, pc, 1, false, false);
    banks.invalidate_targeted(Invalidate::Asid, 8 << 48, &cpu);
    assert!(!banks.guarded_ibtc_matches(pc, 1));

    for (mmu, a1) in [(false, false), (true, false), (true, true)] {
        cpu.sys.sctlr_el1 = u64::from(mmu);
        cpu.sys.tcr_el1 = u64::from(a1) << 22;
        let ctx = smp_ctx(&cpu, false);
        banks.clear_all();
        banks.select(&cpu);
        for ttbr in [0x4000, 7 << 48, 0x4000, 0] {
            banks.install_guarded_ibtc(ctx, pc, 1, true, false);
            let old = std::mem::replace(&mut cpu.sys.ttbr0_el1, ttbr);
            banks.on_ttbr0_write(&cpu, old);
            assert!(banks.guarded_key.is_none());
            assert!(!banks.guarded_ibtc_matches(pc, 1));
        }
        for ttbr in [8 << 48, 0] {
            banks.install_guarded_ibtc(ctx, pc, 1, true, false);
            let old = std::mem::replace(&mut cpu.sys.ttbr1_el1, ttbr);
            assert_eq!(banks.on_ttbr1_write(&cpu, old), mmu && !a1);
            assert!(banks.guarded_key.is_none());
            assert!(!banks.guarded_ibtc_matches(pc, 1));
        }
    }
}
