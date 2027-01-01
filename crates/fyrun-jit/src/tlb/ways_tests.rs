use super::*;
use fyrun_types::Gpa;

const A: u64 = 0x1f_f000; // Last set, slots 1022 and 1023.
const B: u64 = A + (512 << 12);
const C: u64 = B + (512 << 12);
const K: u64 = 0xffff_ff80_0000_0000;

fn bind(tlb: &mut FastTlb, bytes: &mut [u8]) -> Layout {
    let cpu = CpuState::default();
    tlb.bind(
        &cpu,
        false,
        &mut Ram::Slice(Gpa(0), bytes),
        &mut Default::default(),
    );
    Layout::new(&cpu, 1024)
}

fn slot(tag: u64, pa: u64, flags: u32) -> Slot {
    Slot {
        tag,
        mask: !4095,
        pa,
        flags,
        asid: 0,
    }
}

#[test]
fn bank_footprint_and_in_place_rebind_preserve_both_slots() {
    let mut tlb = FastTlb::new(1024);
    let mut ram = vec![0; 8192];
    let mut other = vec![0; 8192];
    let layout = bind(&mut tlb, &mut ram);
    assert_eq!(size_of_val(&tlb), 168);
    assert_eq!(tlb.sets.len(), 512);
    assert_eq!(size_of_val(&tlb.sets[..]), 32768);
    assert_eq!(tlb.entries_ptr() as usize % 64, 0);
    assert_eq!(tlb.eligibility.len(), 1024);
    assert_eq!(
        (tlb.populated.len(), tlb.nonglobal_or_lower.len()),
        (16, 16)
    );
    assert!(tlb.install(layout, slot(A, 4096, READ | WRITE | ATOMIC)));
    assert!(tlb.install(layout, slot(B, 0, READ | WRITE | EXCLUSIVE)));
    bind(&mut tlb, &mut other);
    assert_eq!(tlb.populated[15], 3 << 62);
    assert_eq!(tlb.nonglobal_or_lower[15], 3 << 62);
    for (i, va, pa, exclusive) in [(1022, B, 0, true), (1023, A, 4096, false)] {
        let e = tlb.entry(i);
        assert_eq!(e.tag(), va);
        assert_eq!(va.wrapping_add(e.host_delta), other.as_ptr() as u64 + pa);
        assert!(!tlb.atomic_miss(layout, (8, va, exclusive, exclusive)));
        assert!(tlb.atomic_miss(layout, (8, va, false, !exclusive)));
        assert!(tlb.atomic_miss(layout, (8, va + 1, false, exclusive)));
        assert!(!tlb.conflicts_pa(layout, va, pa));
        assert!(tlb.conflicts_pa(layout, va, pa ^ 4096));
        tlb.prepare_profile(layout, va + 8);
        let p = tlb[layout.set_index(va)];
        assert_eq!(
            (p.tag, p.pa, p.flags),
            (va, pa, u32::from(tlb.eligibility[i]))
        );
    }
    assert!(!tlb.conflicts_pa(layout, C, 0));
    tlb.prepare_profile(layout, C);
    assert_eq!(tlb[layout.set_index(C)].tag, B);
}

#[test]
fn eviction_drops_last_block_and_nonglobal_bits_even_when_way_zero_was_empty() {
    let mut tlb = FastTlb::new(1024);
    let mut ram = vec![0; 4096];
    let l = bind(&mut tlb, &mut ram);
    let global = READ | GLOBAL;
    assert!(tlb.install(l, slot(A, 0, READ | BLOCK)));
    assert!(tlb.install(l, slot(K + B, 0, global)));
    assert_eq!((tlb.occupied, tlb.ng_or_lower, tlb.blocks), (2, 1, [1, 0]));
    tlb.invalidate_va(K + B, false);
    assert!(tlb.install(l, slot(K + C, 0, global)));
    assert_eq!(tlb.entry(1023).tag(), A);
    assert!(tlb.install(l, slot(K + B, 0, global)));
    assert_eq!((tlb.occupied, tlb.ng_or_lower, tlb.blocks), (2, 0, [0, 0]));
    assert_eq!(tlb.nonglobal_or_lower[15], 0);
    tlb.invalidate_va(K + B, true);
    assert!(tlb.install(l, slot(K + C, 0, READ | WRITE | BLOCK)));
    assert_eq!(tlb.entry(1022).wr_tag, K + C);
    assert_eq!(tlb.entry(1023).tag(), u64::MAX);
    assert_eq!((tlb.occupied, tlb.ng_or_lower, tlb.blocks), (1, 1, [0, 1]));
    tlb.invalidate_nonglobal();
    assert_eq!((tlb.occupied, tlb.ng_or_lower, tlb.blocks), (0, 0, [0, 0]));
    assert_eq!(tlb.populated[15], 0);
}

#[test]
fn tbi_aliases_and_code_protection_cover_both_ways() {
    let mut tlb = FastTlb::new(1024);
    let mut ram = vec![0; 4096];
    let l = bind(&mut tlb, &mut ram);
    for flags in [0, WRITE, IC_CLEAN] {
        for va in [A, A | (0xab << 56)] {
            assert!(tlb.install(l, slot(va, 0, READ | WRITE | IC_CLEAN)));
        }
        assert_eq!(tlb.occupied, 2);
        if flags == 0 {
            tlb.invalidate_va(A, false);
        } else {
            tlb.evict_physical_page(0, flags);
        }
        assert_eq!(tlb.occupied, 0);
        for i in l.slots(A) {
            assert_eq!(tlb.eligibility[i], 0);
            assert_eq!(tlb.entry(i).wr_tag, u64::MAX);
        }
    }
}

#[test]
fn rejected_span_removes_only_its_two_endpoints_including_set_wrap() {
    let mut tlb = FastTlb::new(1024);
    let mut ram = vec![0; 4096];
    let l = bind(&mut tlb, &mut ram);
    for tag in [A, B, B + 4096, A + 4096] {
        assert!(tlb.install(l, slot(tag, 0, READ)));
    }
    assert!(tlb.reject_span(l, A + 4092, 8, false));
    assert_eq!(tlb.occupied, 2);
    assert_eq!(tlb.entry(1022).tag(), B);
    assert_eq!(tlb.entry(1).tag(), B + 4096);
    assert!(!tlb.reject_span(l, B, 8, false));
    assert!(tlb.reject_span(l, B, 8, true));
    assert_eq!(tlb.occupied, 1);
    assert_eq!(tlb.entry(1).tag(), B + 4096);
}
