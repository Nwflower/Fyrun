use super::*;
use crate::lower::sys::SysMode;

fn test_ctx(lower: u8, upper: u8) -> IbtcContext {
    IbtcContext {
        el: 1,
        mmu: true,
        layout: Layout {
            mask: 31,
            lower,
            upper,
            check_sp: false,
            check_alignment: false,
        },
        policy: 0,
        smp: false,
        pan: false,
        uao: false,
        watch: false,
        mode: SysMode::default(),
    }
}

#[test]
fn range_ibtc_probes_all_pages_and_respects_asids_and_blocks() {
    let mut banks = FastTlbBanks::new(64);
    let mut cpu = CpuState::default();
    cpu.sys.sctlr_el1 = 1;
    cpu.sys.ttbr0_el1 = 7 << 48;
    banks.select(&cpu);
    let ctx = test_ctx(12, 12);
    let mut guarded = ctx;
    guarded.smp = true;
    guarded.mode.lockfree_smp_store = false;
    let local = 0xaa00_0000_0000_7ffcu64;
    let global = 0x5010;
    let end = 0x8004;
    let kernel = 0xffff_8000_0000_9020;
    let hits = |banks: &FastTlbBanks| {
        [local, global, end, kernel].map(|pc| banks.active_ibtc_matches(pc, 1))
    };
    let operand = (8 << 48) | (1 << 46) | (1 << 39) | 4;
    banks.install_ibtc(ctx, local, 1, false, false);
    banks.install_guarded_ibtc(guarded, local, 1, false, false);
    assert!(
        banks
            .active_bank()
            .ibtc
            .should_scan_pages(0x4000, 12, 4, false)
    );
    assert!(
        !banks
            .active_bank()
            .ibtc
            .should_scan_pages(0x10000, 12, 4, false)
    );
    for pc in [global, end, kernel] {
        banks.install_ibtc(ctx, pc, 1, true, false);
        banks.install_guarded_ibtc(guarded, pc, 1, true, false);
    }
    assert_eq!(hits(&banks), [true; 4]);
    banks.invalidate_targeted(Invalidate::VaRange, operand, &cpu);
    assert_eq!(hits(&banks), [true, false, true, true]);
    assert!(banks.guarded_ibtc_matches(local, 1));
    assert!(!banks.guarded_ibtc_matches(global, 1));
    assert!(banks.guarded_ibtc_matches(end, 1));
    banks.invalidate_targeted(Invalidate::AllAsidsVaRange, operand, &cpu);
    assert_eq!(hits(&banks), [false, false, true, true]);
    assert!(!banks.guarded_ibtc_matches(local, 1));
    assert!(banks.guarded_ibtc_matches(end, 1));

    banks.install_ibtc(ctx, local, 1, false, true);
    banks.invalidate_targeted(Invalidate::VaRange, operand, &cpu);
    assert_eq!(hits(&banks), [true, false, false, true]);
    assert!(banks.active_bank().ibtc.has_block[0]);
    banks.invalidate_targeted(Invalidate::AllAsidsVaRange, operand, &cpu);
    assert_eq!(hits(&banks), [false, false, false, true]);
    assert!(!banks.active_bank().ibtc.has_block[0]);
    banks.invalidate_targeted(Invalidate::VaRange, 0, &cpu);
    assert_eq!(hits(&banks), [false; 4]);
}

#[test]
fn fast_range_preserves_collisions_and_handles_mixed_granules() {
    use crate::tlb::{BLOCK, GLOBAL, READ};
    use fyrun_types::Gpa;
    let mut banks = FastTlbBanks::new(64);
    let mut cpu = CpuState::default();
    cpu.sys.sctlr_el1 = 1;
    cpu.sys.ttbr0_el1 = 7 << 48;
    banks.select(&cpu);
    let layout = Layout::new(&cpu, 64);
    let mut ram = [0u8; 64];
    let tlb = banks.active_tlb_mut();
    tlb.bind(
        &cpu,
        false,
        &mut Ram::Slice(Gpa(0), &mut ram),
        &mut crate::JitStats::default(),
    );
    let upper = 0xffff_8000_0000_6000;
    let local = 0xab00_0000_0000_4000;
    let global = 0x5000;
    let outside = 0x9000;
    let install = |tlb: &mut FastTlb, tag, flags| {
        let slot = Slot {
            tag,
            flags: READ | flags,
            ..Default::default()
        };
        tlb.install_set_entry(layout.set_index(tag), slot.entry(0), slot.flags as u8);
    };
    let hits = |banks: &FastTlbBanks| {
        [local, global, outside, upper].map(|va| {
            layout
                .slots(va)
                .any(|i| banks.active_tlb().entry(i).rd_tag == va)
        })
    };
    install(tlb, upper, GLOBAL);
    install(tlb, outside, 0);
    install(tlb, local, 0);
    install(tlb, global, GLOBAL);
    let four = (8 << 48) | (1 << 46) | (1 << 39) | 4;
    banks.invalidate_targeted(Invalidate::VaRange, four, &cpu);
    assert_eq!(hits(&banks), [true, false, true, true]);
    banks.invalidate_targeted(Invalidate::AllAsidsVaRange, four, &cpu);
    assert_eq!(hits(&banks), [false, false, true, true]);

    install(banks.active_tlb_mut(), global, GLOBAL | BLOCK);
    install(banks.active_tlb_mut(), local, BLOCK);
    banks.invalidate_targeted(Invalidate::VaRange, four, &cpu);
    assert_eq!(hits(&banks), [true, false, true, true]);
    assert!(banks.active_tlb().blocks[0] > 0);
    banks.invalidate_targeted(Invalidate::AllAsidsVaRange, four, &cpu);
    assert_eq!(hits(&banks), [false, false, true, true]);
    assert_eq!(banks.active_tlb().blocks[0], 0);
    // Two 16K granules span the 4K page at 0x9000.
    banks.invalidate_targeted(Invalidate::AllAsidsVaRange, (2 << 46) | 1, &cpu);
    assert_eq!(hits(&banks), [false, false, false, true]);
    banks.invalidate_targeted(Invalidate::VaRange, 0, &cpu);
    assert_eq!(hits(&banks), [false; 4]);
}
