use super::*;
use crate::lower::sys::SysMode;
use crate::tlb::Layout;

struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn next_range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }

    fn next_bool(&mut self) -> bool {
        self.next_u64() & 1 != 0
    }
}

fn test_ctx(lower: u8, upper: u8) -> IbtcContext {
    IbtcContext {
        el: 1,
        mmu: true,
        layout: Layout {
            mask: 63,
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

#[derive(Clone, Copy)]
struct RefSlot {
    pc: u64,
    target: u64,
    global: bool,
}

struct RefIbtc {
    slots: Vec<Option<RefSlot>>,
    has_block: [bool; 2],
}

impl RefIbtc {
    fn new() -> Self {
        Self {
            slots: vec![None; IBTC_LEN],
            has_block: [false; 2],
        }
    }

    fn install(&mut self, pc: u64, target: u64, global: bool, is_block: bool) {
        self.invalidate_pc(pc);
        if target == 0 || pc == IbtcEntry::EMPTY.pc {
            return;
        }
        let slot = ibtc_slot(pc);
        if let Some(old) = self.slots[slot].replace(RefSlot { pc, target, global }) {
            self.slots[slot + 1] = Some(old);
        }
        let upper = pc & (1 << 55) != 0;
        self.has_block[usize::from(upper)] |= is_block;
    }

    fn invalidate_pc(&mut self, pc: u64) {
        for slot in &mut self.slots {
            if slot.is_some_and(|e| e.pc == pc) {
                *slot = None;
            }
        }
    }

    fn clear(&mut self) {
        self.slots.fill(None);
        self.has_block = [false; 2];
    }

    fn sync_block(&mut self) {
        if self.slots.iter().all(Option::is_none) {
            self.has_block = [false; 2];
        }
    }

    fn invalidate_lower_and_nonglobal(&mut self, asid_changed: bool) {
        for slot in &mut self.slots {
            if let Some(e) = *slot {
                let upper = e.pc & (1 << 55) != 0;
                if (!upper || !e.global) && (asid_changed || !upper) {
                    *slot = None;
                }
            }
        }
        self.has_block[0] = false;
        self.sync_block();
    }

    fn invalidate_nonglobal(&mut self) {
        for slot in &mut self.slots {
            if slot.is_some_and(|e| !e.global) {
                *slot = None;
            }
        }
        self.sync_block();
    }

    fn invalidate_va(&mut self, va: u64, shift: u8, only_global: bool) {
        let upper = va & (1 << 55) != 0;
        let half_has_block = self.has_block[usize::from(upper)];
        let target_page = page_key(va, shift);
        for slot in &mut self.slots {
            if let Some(e) = *slot {
                if only_global && !e.global {
                    continue;
                }
                let hit = if half_has_block {
                    (e.pc & (1 << 55) != 0) == upper
                } else {
                    page_key(e.pc, shift) == target_page
                };
                if hit {
                    *slot = None;
                }
            }
        }
        if half_has_block && !only_global {
            self.has_block[usize::from(upper)] = false;
        }
        self.sync_block();
    }

    fn assert_matches(&self, bank: &IbtcState, label: &str) {
        for (i, ref_slot) in self.slots.iter().enumerate() {
            let expected = match ref_slot {
                Some(e) => IbtcEntry {
                    pc: e.pc,
                    target: e.target,
                },
                None => IbtcEntry::EMPTY,
            };
            assert_eq!(bank.table.entries[i].pc, expected.pc, "{label} slot {i} pc");
            assert_eq!(
                bank.table.entries[i].target, expected.target,
                "{label} slot {i} target"
            );
            let (w, bit) = (i >> 6, 1u64 << (i & 63));
            let occ = bank.occupied[w] & bit != 0;
            assert_eq!(occ, ref_slot.is_some(), "{label} slot {i} occ");
            assert_eq!(
                bank.global[w] & bit != 0,
                ref_slot.is_some_and(|e| e.global),
                "{label} slot {i} global"
            );
            assert_eq!(
                bank.lower_or_nonglobal[w] & bit != 0,
                ref_slot.is_some_and(|e| e.pc & (1 << 55) == 0 || !e.global),
                "{label} slot {i} lower or nonglobal"
            );
        }
    }
}

fn random_pc(rng: &mut Rng, upper: bool, page_pool: &[u64]) -> u64 {
    let page = page_pool[rng.next_range(page_pool.len())];
    let offset = (rng.next_u64() & 0x0ffc) & !3;
    let tbi = match rng.next_range(3) {
        0 => 0u64,
        1 => 0xaa00_0000_0000_0000,
        _ => 0xff00_0000_0000_0000,
    };
    let sign = if upper { 0x00ff_8000_0000_0000 } else { 0 };
    tbi | sign | (page << 12) | offset
}

#[test]
fn colliding_installs_promote_refresh_and_evict_only_way_one() {
    let mut bank = IbtcState::new();
    bank.ctx = Some(test_ctx(12, 12));
    // The hash uses bits 2..34. Vary higher bits to force a shared set.
    let a = 0xffff_8000_0000_1000;
    let (b, c) = (a + (1 << 34), a + (2 << 34));
    let s = ibtc_slot(a);
    assert_eq!([ibtc_slot(b), ibtc_slot(c)], [s; 2]);
    let ways = |bank: &IbtcState| [bank.table.entries[s].pc, bank.table.entries[s + 1].pc];
    let mut reference = RefIbtc::new();
    for (pc, target, global, order) in [
        (a, 1, true, [a, IbtcEntry::EMPTY.pc]),
        (b, 2, false, [b, a]),
        (c, 3, false, [c, b]),
        (c, 4, true, [c, b]),
        (b, 5, true, [b, c]),
        (b, 6, false, [b, c]),
    ] {
        bank.install(pc, target, global, false);
        reference.install(pc, target, global, false);
        reference.assert_matches(&bank, "colliding installs");
        assert_eq!(ways(&bank), order);
        assert!(bank.matches(pc, target));
        assert_eq!(
            bank.has_global,
            reference.slots.iter().flatten().any(|e| e.global)
        );
        assert_eq!(
            bank.has_lower_or_nonglobal,
            reference.slots.iter().flatten().any(|e| !e.global)
        );
    }
    assert!(!bank.matches(a, 1));
    assert!(!bank.matches(b, 5));
    assert!(bank.matches(c, 4));
    assert!(!bank.matches(IbtcEntry::EMPTY.pc, 0));

    bank.invalidate_pc(b);
    assert_eq!(ways(&bank), [IbtcEntry::EMPTY.pc, c]);
    bank.install(c, 7, true, false);
    assert_eq!(ways(&bank), [c, IbtcEntry::EMPTY.pc]);
    bank.install(a, 8, false, false);
    bank.install(c, 0, true, false);
    assert_eq!(ways(&bank), [a, IbtcEntry::EMPTY.pc]);
}

#[test]
fn bloom_invalidate_va_matches_bruteforce_across_granules_and_flags() {
    let layouts = [(12u8, 12u8), (14, 14), (12, 14), (14, 12)];
    let pages: Vec<u64> = (0..128u64).collect();
    let mut rng = Rng(0x5eed_c0de_1234_5678);

    for (lower, upper_shift) in layouts {
        let mut bank = IbtcState::new();
        let ctx = test_ctx(lower, upper_shift);
        bank.ctx = Some(ctx);
        let mut ref_ibtc = RefIbtc::new();
        let label = format!("layout=({lower},{upper_shift})");

        for step in 0..8_000 {
            match rng.next_range(100) {
                0..=54 => {
                    let is_upper = rng.next_bool();
                    let pc = random_pc(&mut rng, is_upper, &pages);
                    let target = (rng.next_u64() & 0x7fff_ffff) | 1;
                    let global = rng.next_bool();
                    let is_block = rng.next_range(40) == 0;
                    bank.install(pc, target, global, is_block);
                    ref_ibtc.install(pc, target, global, is_block);
                }
                55..=82 => {
                    let is_upper = rng.next_bool();
                    let va = random_pc(&mut rng, is_upper, &pages) & 0x00ff_ffff_ffff_ffff;
                    let shift = ctx.layout.shift(va);
                    let only_global = rng.next_bool();
                    bank.invalidate_va(va, shift, only_global);
                    ref_ibtc.invalidate_va(va, shift, only_global);
                }
                83..=88 => {
                    let is_upper = rng.next_bool();
                    let pc = random_pc(&mut rng, is_upper, &pages);
                    bank.invalidate_pc(pc);
                    ref_ibtc.invalidate_pc(pc);
                }
                89..=92 => {
                    let asid_changed = rng.next_bool();
                    bank.invalidate_lower_and_nonglobal(asid_changed);
                    ref_ibtc.invalidate_lower_and_nonglobal(asid_changed);
                }
                93..=96 => {
                    bank.invalidate_nonglobal();
                    ref_ibtc.invalidate_nonglobal();
                }
                _ => {
                    bank.clear();
                    ref_ibtc.clear();
                }
            }
            if step % 25 == 0 {
                ref_ibtc.assert_matches(&bank, &label);
            }
        }
        ref_ibtc.assert_matches(&bank, &label);
    }
}

#[test]
fn non_matching_data_page_tlbi_va_skips_scan() {
    let mut bank = IbtcState::new();
    let ctx = test_ctx(12, 12);
    bank.ctx = Some(ctx);

    // Empty bank always skips.
    assert!(!bank.should_scan(0x00ff_ff80_0020_0000, 12, false));
    assert!(!bank.should_scan(0x0000_0000_0020_0000, 12, true));

    // Only non-global lower entries: only_global=true skips immediately.
    for i in 0..32u64 {
        bank.install(0x40_0000 + i * 0x1000, 0x1000 + i, false, false);
    }
    assert!(!bank.has_global);
    assert!(!bank.should_scan(0x40_0000, 12, true));
    assert!(bank.should_scan(0x40_0000, 12, false));

    // Clearing all entries zeroes bloom and global flag.
    bank.clear();
    assert!(!bank.has_global);
    assert_eq!(bank.page_bloom, [0; IBTC_BLOOM_WORDS]);

    // Only global upper entries: lower-half VA skips immediately.
    for i in 0..64u64 {
        bank.install(0xffff_ff80_0000_0000 + i * 0x1000, 0x2000 + i, true, false);
    }
    assert!(bank.has_global);
    assert!(!bank.has_lower_or_nonglobal);
    assert!(!bank.should_scan(0x0000_0000_0010_0000, 12, false));
    assert!(bank.should_scan(0x00ff_ff80_0000_0000, 12, true));

    // Unrelated data pages overwhelmingly skip via bloom (expected >95% for 64 pages in 512 bits).
    let mut skipped = 0usize;
    let total = 10_000usize;
    for i in 0..total as u64 {
        let data_va = 0x00ff_ff80_1000_0000 + i * 0x1000;
        if !bank.should_scan(data_va, 12, false) {
            skipped += 1;
        }
    }
    assert!(
        skipped > 9_000,
        "expected >90% bloom skip rate, got {skipped}/{total}"
    );

    // Block mapping in upper half forces scan for upper half, never skips via bloom.
    bank.install(0xffff_ff80_0200_0000, 0x3000, true, true);
    assert!(bank.should_scan(0x00ff_ff80_9999_0000, 12, false));
    assert!(bank.should_scan(0x00ff_ff80_9999_0000, 12, true));

    // Block invalidation clears the upper half and empties the bank (bloom + global cleared).
    bank.invalidate_va(0x00ff_ff80_0000_0000, 12, false);
    assert!(!bank.has_block[1]);
    assert!(!bank.has_occupied);
    assert!(!bank.has_global);
    assert_eq!(bank.page_bloom, [0; IBTC_BLOOM_WORDS]);

    // Shift mismatch never skips unsafely while entries are live.
    bank.install(0xffff_ff80_0000_0000, 0x2000, true, false);
    assert!(bank.should_scan(0x00ff_ff80_9999_0000, 14, false));

    // Pruning the last non-block entry clears bloom and global flag.
    bank.invalidate_va(0x00ff_ff80_0000_0000, 12, false);
    assert!(!bank.has_occupied);
    assert!(!bank.has_global);
    assert_eq!(bank.page_bloom, [0; IBTC_BLOOM_WORDS]);
}

#[test]
fn install_without_ctx_falls_back_conservatively() {
    let mut bank = IbtcState::new();
    bank.install(0x5000, 0x1234, true, false);
    assert!(bank.page_bloom.iter().all(|&w| w == !0));
    assert!(bank.should_scan(0x9000, 12, false));
    bank.invalidate_va(0x5000, 12, true);
    assert!(!bank.has_occupied);
    assert!(!bank.has_global);
    assert_eq!(bank.page_bloom, [0; IBTC_BLOOM_WORDS]);
}

#[test]
fn prune_recomputes_has_global_when_last_global_entry_evicted() {
    let mut bank = IbtcState::new();
    bank.ctx = Some(test_ctx(12, 12));
    bank.install(0x1000, 0x100, false, false);
    bank.install(0xffff_ff80_0000_2000, 0x200, true, false);
    assert!(bank.has_global);
    bank.invalidate_va(0x00ff_ff80_0000_2000, 12, true);
    assert!(bank.has_occupied);
    assert!(!bank.has_global);
    assert!(!bank.should_scan(0x1000, 12, true));
    assert!(bank.should_scan(0x1000, 12, false));
}
