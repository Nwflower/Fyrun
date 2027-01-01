//! Four ways per set. Each entry covers one *guest* granule even for block mappings.
use crate::{AccessKind, ExecutionStats, Interpreter, Invalidate, TlbiRange};
use fyrun_types::VmmError;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Tag {
    pub page: u64,
    pub shift: u8,
    pub asid: u16,
    pub regime: u8,
}

impl Tag {
    pub const EL0: u8 = 0;
    pub const EL1_PAN0: u8 = 1;
    pub const EL1_PAN1: u8 = 2;

    /// Encode the effective EL (0 or 1) and PAN without adding a lookup field.
    pub const fn regime(el: u8, pan: bool) -> u8 {
        el << pan as u8
    }
}

#[derive(Clone, Copy)]
pub struct Mapping {
    pub base: u64,
    pub level: u8,
    pub global: bool,
    pub device: bool,
    pub read: bool,
    pub write: bool,
    pub execute: bool,
}

#[derive(Clone, Copy)]
struct Entry {
    tag: Tag,
    mapping: Mapping,
}

#[derive(Clone, Default)]
struct Set {
    ways: [Option<Entry>; 4],
    victim: usize,
}

#[derive(Clone, Copy)]
enum Target {
    All,
    Va(u64),
    Range(TlbiRange),
}

struct Table {
    sets: Vec<Set>,
    occupied: usize,
    // One bit per slot that may contain a block or an uncommon granule.
    // Replacement may leave stale bits. A targeted scan refreshes them.
    exceptional: Vec<u64>,
}

impl Table {
    fn new(count: usize) -> Result<Self, VmmError> {
        let mut sets = Vec::new();
        sets.try_reserve_exact(count)
            .map_err(|e| VmmError::InvalidConfig(e.to_string()))?;
        sets.resize(count, Set::default());
        let words = count.div_ceil(16);
        let mut exceptional = Vec::new();
        exceptional
            .try_reserve_exact(words)
            .map_err(|e| VmmError::InvalidConfig(e.to_string()))?;
        exceptional.resize(words, 0);
        Ok(Self {
            sets,
            occupied: 0,
            exceptional,
        })
    }

    // Global tags use ASID zero. Odd multiplication permutes the low ASID
    // bits for any power-of-two set count.
    fn index(&self, tag: Tag) -> usize {
        let mix = usize::from(tag.asid).wrapping_mul(0x9e37);
        ((tag.page >> tag.shift) as usize ^ mix) & (self.sets.len() - 1)
    }

    fn lookup(&self, tag: Tag) -> Option<Mapping> {
        if self.occupied == 0 {
            return None;
        }
        self.sets[self.index(tag)]
            .ways
            .iter()
            .flatten()
            .find(|e| e.tag == tag)
            .map(|e| e.mapping)
    }

    fn remove(&mut self, tag: Tag) {
        if self.occupied != 0 {
            let index = self.index(tag);
            for slot in &mut self.sets[index].ways {
                if slot.is_some_and(|e| e.tag == tag) {
                    *slot = None;
                    self.occupied -= 1;
                    return;
                }
            }
        }
    }

    fn insert(&mut self, entry: Entry) {
        let index = self.index(entry.tag);
        let set = &mut self.sets[index];
        let slot = if let Some(i) = set
            .ways
            .iter()
            .position(|s| s.is_some_and(|e| e.tag == entry.tag))
        {
            i
        } else {
            let i = set
                .ways
                .iter()
                .position(Option::is_none)
                .unwrap_or(set.victim);
            set.victim = (i + 1) % set.ways.len();
            self.occupied += usize::from(set.ways[i].is_none());
            i
        };
        set.ways[slot] = Some(entry);
        if entry.needs_scan() {
            let bit = index * 4 + slot;
            self.exceptional[bit / 64] |= 1 << (bit % 64);
        }
    }

    fn invalidate(&mut self, target: Target, asid: Option<u16>) -> u64 {
        if self.occupied == 0 {
            return 0;
        }
        let before = self.occupied;
        let indexed = match target {
            Target::Va(va) => Some((va, va)),
            Target::Range(r) if r.pages <= 16 && matches!(r.tg_shift, 12 | 14) => {
                Some((r.start, r.end - 1))
            }
            _ => None,
        };
        if let (Some(id), Some((start, last))) = (asid, indexed) {
            // Cover distinct sets at both supported page sizes, even if TG differs.
            for shift in [12, 14] {
                for page in (start >> shift)..=(last >> shift) {
                    let i = self.index(Tag {
                        page: page << shift,
                        shift,
                        asid: id,
                        regime: Tag::EL0,
                    });
                    self.invalidate_set(i, target, asid);
                }
            }
            for word in 0..self.exceptional.len() {
                let mut bits = self.exceptional[word];
                while bits != 0 {
                    let i = word * 64 + bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    let slot = &mut self.sets[i / 4].ways[i % 4];
                    if let Some(entry) = slot
                        && entry.needs_scan()
                    {
                        if !entry.matches_invalidation(target, asid) {
                            continue;
                        }
                        *slot = None;
                        self.occupied -= 1;
                    }
                    self.exceptional[word] &= !(1 << (i % 64));
                }
            }
        } else {
            for i in 0..self.sets.len() {
                self.invalidate_set(i, target, asid);
                if self.occupied == 0 {
                    break;
                }
            }
        }
        if self.occupied == 0 {
            self.exceptional.fill(0);
        }
        (before - self.occupied) as u64
    }

    fn invalidate_set(&mut self, i: usize, target: Target, asid: Option<u16>) {
        for slot in &mut self.sets[i].ways {
            if slot.is_some_and(|e| e.matches_invalidation(target, asid)) {
                *slot = None;
                self.occupied -= 1;
            }
        }
    }
}

impl Entry {
    fn needs_scan(&self) -> bool {
        self.mapping.level != 3 || !matches!(self.tag.shift, 12 | 14)
    }

    fn matches_invalidation(self, target: Target, asid: Option<u16>) -> bool {
        if asid.is_some_and(|id| id != self.tag.asid) {
            return false;
        }
        let shift = match self.mapping.level {
            1 => 30,
            2 => 2 * self.tag.shift - 3,
            _ => self.tag.shift,
        };
        let page = self.tag.page & 0x00ff_ffff_ffff_ffff;
        match target {
            Target::All => true,
            Target::Va(va) => va >> shift == page >> shift,
            Target::Range(range) => {
                let size = 1u64 << shift;
                range.overlaps(page & !(size - 1), size)
            }
        }
    }
}

pub struct SoftTlb {
    global: Table,
    local: Table,
}

impl SoftTlb {
    pub(crate) fn new(entries: u32) -> Result<Self, VmmError> {
        if entries < 4 {
            return Err(VmmError::InvalidConfig(
                "SoftTLB requires at least four entries".into(),
            ));
        }
        let count = entries as usize / 4;
        Ok(Self {
            global: Table::new(count)?,
            local: Table::new(count)?,
        })
    }

    pub fn lookup(
        &self,
        tag: Tag,
        kind: AccessKind,
        stats: &mut ExecutionStats,
    ) -> Option<Mapping> {
        let shared = Tag { asid: 0, ..tag };
        let local = || self.local.lookup(tag);
        let global = || self.global.lookup(shared);
        let mapping = if tag.page & (1 << 55) == 0 {
            local().or_else(global)
        } else {
            global().or_else(local)
        }?;
        stats.tlb_hits += 1;
        stats.data_hits += u64::from(kind != AccessKind::Fetch);
        Some(mapping)
    }

    pub(crate) fn insert(
        &mut self,
        tag: Tag,
        mapping: Mapping,
        kind: AccessKind,
        stats: &mut ExecutionStats,
    ) {
        let shared = Tag { asid: 0, ..tag };
        if mapping.global {
            self.local.remove(tag);
            self.global.insert(Entry {
                tag: shared,
                mapping,
            });
        } else {
            self.global.remove(shared);
            self.local.insert(Entry { tag, mapping });
        }
        stats.tlb_refills += 1;
        stats.data_refills += u64::from(kind != AccessKind::Fetch);
    }

    fn invalidate(&mut self, kind: Invalidate, operand: u64, asid: u16) -> u64 {
        use Invalidate::*;
        let (target, local_asid) = match kind {
            All => (Target::All, None),
            Asid => return self.local.invalidate(Target::All, Some(asid)),
            Va | AllAsidsVa => {
                // Xt[43:0] represents VA[55:12]. Ignore the optional TTL hint.
                let va = (operand << 12) & 0x00ff_ffff_ffff_ffff;
                (Target::Va(va), (kind == Va).then_some(asid))
            }
            VaRange | AllAsidsVaRange => match TlbiRange::decode(operand) {
                Some(r) => (Target::Range(r), (kind == VaRange).then_some(asid)),
                None => (Target::All, None),
            },
        };
        // Global tags always use ASID zero, even for ASID-scoped operations.
        self.local.invalidate(target, local_asid)
            + self.global.invalidate(target, local_asid.map(|_| 0))
    }
}

impl<P> Interpreter<P> {
    pub(crate) fn invalidate(&mut self, kind: Invalidate, operand: u64) {
        if let Some(cache) = &mut self.cache {
            self.stats.tlb_invalidations +=
                cache.invalidate(kind, operand, self.cpu.sys.asid(operand));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TranslationMode;
    use fyrun_memory::GuestMemoryManager;
    const RAM_BASE: u64 = 0x4000_0000;

    const PAGE: Tag = Tag {
        page: 0x4000,
        shift: 12,
        asid: 0,
        regime: Tag::EL1_PAN0,
    };

    fn fill(vm: &mut Interpreter<&GuestMemoryManager>, page: u64, asid: u16, global: bool) {
        let tag = Tag { page, asid, ..PAGE };
        vm.cache.as_mut().unwrap().insert(
            tag,
            mapping(RAM_BASE + page, global),
            AccessKind::Fetch,
            &mut vm.stats,
        );
    }

    fn mapping(base: u64, global: bool) -> Mapping {
        Mapping {
            base,
            level: 3,
            global,
            device: false,
            read: true,
            write: true,
            execute: true,
        }
    }

    #[test]
    fn tlbi_range_matches_individual_4k_invalidations() -> Result<(), VmmError> {
        use Invalidate::*;
        for (range, single) in [(VaRange, Va), (AllAsidsVaRange, AllAsidsVa)] {
            for (tg, shift) in [(1u64, 12), (2, 14), (3, 16)] {
                for (count, fields) in [(4, 1u64 << 39), (64, 1 << 44)] {
                    for start in [0x4001_0000u64, 0xffff_fe00_4001_0000] {
                        let end = start + (count << shift);
                        let operand = (7 << 48)
                            | (tg << 46)
                            | fields
                            | (3 << 37)
                            | ((start >> shift) & crate::ones(37));
                        let mut actual = SoftTlb::new(8192)?;
                        let mut expected = SoftTlb::new(8192)?;
                        let entries = [
                            (start - 4096, 12, 3),
                            (start, 12, 3),
                            (start ^ (0xab << 56), 12, 3),
                            (start + 4096, 12, 3),
                            (end - 4096, 12, 3),
                            (end, 12, 3),
                            (start ^ (1 << 55), 12, 3),
                            (start, 14, 3),
                            (start - 0x10000, 12, 2),
                            (start - 0x10000, 14, 2),
                            (start - 0x8000, 12, 1),
                            (start + (1 << 30) + 0x6000, 12, 1),
                        ];
                        let mut stats = ExecutionStats::default();
                        for cache in [&mut actual, &mut expected] {
                            for (page, shift, level) in entries {
                                for (asid, global) in [(7, false), (8, false), (0, true)] {
                                    let tag = Tag {
                                        page,
                                        shift,
                                        asid,
                                        ..PAGE
                                    };
                                    let mut entry = mapping(page, global);
                                    entry.level = level;
                                    cache.insert(tag, entry, AccessKind::Read, &mut stats);
                                }
                            }
                        }
                        let removed: u64 = (start..end)
                            .step_by(4096)
                            .map(|va| expected.invalidate(single, va >> 12, 7))
                            .sum();
                        assert_eq!(removed, if range == VaRange { 16 } else { 24 });
                        assert_eq!(actual.invalidate(range, operand, 7), removed);
                        for (a, e) in [
                            (&actual.local, &expected.local),
                            (&actual.global, &expected.global),
                        ] {
                            assert_eq!(a.occupied, e.occupied);
                            for (a, e) in a.sets.iter().zip(&e.sets) {
                                let ids = |s: &Set| {
                                    s.ways
                                        .map(|w| w.map(|v| (v.tag.page, v.tag.asid, v.tag.shift)))
                                };
                                assert_eq!(ids(a), ids(e));
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn invalid_tlbi_range_flushes_both_tables() -> Result<(), VmmError> {
        for operand in [0, (1 << 46) | crate::ones(37)] {
            let mut cache = SoftTlb::new(64)?;
            let mut stats = ExecutionStats::default();
            let tag = Tag { asid: 8, ..PAGE };
            cache.insert(tag, mapping(0, false), AccessKind::Read, &mut stats);
            cache.insert(PAGE, mapping(0, true), AccessKind::Read, &mut stats);
            assert_eq!(cache.invalidate(Invalidate::VaRange, operand, 7), 2);
        }
        Ok(())
    }

    #[test]
    fn indexed_va_matches_full_scan_after_replacement() -> Result<(), VmmError> {
        for global in [false, true] {
            let mut table = Table::new(256)?;
            let mut seed = 11u64;
            for n in 0..4096 {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                let shift = [12, 14, 16][(seed >> 32) as usize % 3];
                let asid = if global { 0 } else { (seed >> 19) as u16 % 7 };
                let page = (seed & 0xfff0_0000_0000_0000) | (((seed >> 28) & 511) << shift);
                let tag = Tag {
                    page,
                    shift,
                    asid,
                    regime: (seed % 3) as u8,
                };
                let mut entry = Entry {
                    tag,
                    mapping: mapping(n, global),
                };
                table.insert(entry);
                if n % 5 == 0 {
                    entry.mapping.level = 2;
                    table.insert(entry);
                }
                if n % 11 == 0 {
                    table.remove(tag);
                }
                if n % 3 != 0 {
                    continue;
                }
                let va = (page & 0x00ff_ffff_ffff_ffff) ^ ((n % 2) << 12);
                let mut expected = table.sets.clone();
                let before = table.occupied;
                let mut removed = 0;
                for slot in expected.iter_mut().flat_map(|s| &mut s.ways) {
                    if slot.is_some_and(|e| e.matches_invalidation(Target::Va(va), Some(asid))) {
                        *slot = None;
                        removed += 1;
                    }
                }
                assert_eq!(table.invalidate(Target::Va(va), Some(asid)), removed);
                assert_eq!(table.occupied, before - removed as usize);
                for (a, b) in table.sets.iter().zip(expected) {
                    let ids = |set: &Set| set.ways.map(|e| e.map(|e| e.mapping.base));
                    assert_eq!(ids(a), ids(&b));
                }
            }
        }
        Ok(())
    }

    #[test]
    fn same_va_uses_distinct_sets_and_global_lookup_ignores_asid() -> Result<(), VmmError> {
        let mut cache = SoftTlb::new(128)?;
        let mut stats = ExecutionStats::default();
        let upper = Tag {
            page: 0xffff_ff80_0000_4000,
            ..PAGE
        };
        let mut seen = [false; 32];
        for asid in 0..32 {
            let tag = Tag { asid, ..upper };
            assert!(!std::mem::replace(&mut seen[cache.local.index(tag)], true));
            cache.insert(
                tag,
                mapping(u64::from(asid) << 12, false),
                AccessKind::Read,
                &mut stats,
            );
        }
        cache.insert(PAGE, mapping(RAM_BASE, true), AccessKind::Fetch, &mut stats);
        for asid in 0..32 {
            let mut read = |tag| {
                cache
                    .lookup(tag, AccessKind::Read, &mut stats)
                    .map(|m| m.base)
            };
            assert_eq!(read(Tag { asid, ..upper }), Some(u64::from(asid) << 12));
            assert_eq!(read(Tag { asid, ..PAGE }), Some(RAM_BASE));
        }
        assert_eq!((stats.tlb_hits, stats.data_hits), (64, 64));
        assert_eq!((stats.tlb_refills, stats.data_refills), (33, 32));
        Ok(())
    }

    #[test]
    fn replacement_never_leaves_an_older_translation() -> Result<(), VmmError> {
        let mut cache = SoftTlb::new(4)?;
        let mut stats = ExecutionStats::default();
        let tag = Tag { asid: 5, ..PAGE };
        for (i, global) in [false, false, true, true, false].into_iter().enumerate() {
            let base = RAM_BASE + ((i as u64) << 12);
            cache.insert(tag, mapping(base, global), AccessKind::Fetch, &mut stats);
            assert_eq!(
                cache
                    .lookup(tag, AccessKind::Fetch, &mut stats)
                    .map(|m| m.base),
                Some(base)
            );
            assert_eq!(cache.global.occupied + cache.local.occupied, 1);
        }
        assert_eq!(cache.invalidate(Invalidate::Asid, 0, tag.asid), 1);
        assert!(cache.lookup(tag, AccessKind::Fetch, &mut stats).is_none());
        Ok(())
    }

    #[test]
    fn targeted_va_obeys_block_size_and_ignores_ttl() -> Result<(), VmmError> {
        let m = GuestMemoryManager::new_ram(fyrun_types::MemoryLayout::linux_default(), 4 << 20)?;
        let mut vm = Interpreter::new(
            crate::default_macos_config(),
            TranslationMode::SoftTlb,
            &m,
            0,
        )?;
        for (level, shift, bits) in [(1, 12, 30), (2, 12, 21), (2, 14, 25), (3, 14, 14)] {
            let tag = Tag {
                page: 0xffff_ff80_0000_0000,
                shift,
                regime: Tag::EL1_PAN0,
                asid: 7,
            };
            let operand = |offset: u64| {
                (7 << 48) | (0xa << 44) | (((tag.page + offset) >> 12) & ((1u64 << 44) - 1))
            };
            let before = vm.stats.tlb_invalidations;
            for global in [false, true] {
                let tag = Tag {
                    asid: if global { 8 } else { 7 },
                    ..tag
                };
                let entry = Mapping {
                    level,
                    ..mapping(RAM_BASE, global)
                };
                vm.cache
                    .as_mut()
                    .unwrap()
                    .insert(tag, entry, AccessKind::Read, &mut vm.stats);
            }
            vm.invalidate(Invalidate::Va, operand(1 << bits));
            assert_eq!(vm.stats.tlb_invalidations, before);
            vm.invalidate(Invalidate::Va, operand((1 << bits) - 4096));
            assert_eq!(vm.stats.tlb_invalidations, before + 2);
        }
        Ok(())
    }

    #[test]
    fn empty_hint_tracks_full_flushes_and_pan_without_losing_targeted_counts()
    -> Result<(), VmmError> {
        use Invalidate::*;
        let m = GuestMemoryManager::new_ram(fyrun_types::MemoryLayout::linux_default(), 4 << 20)?;
        let mut vm = Interpreter::new(
            crate::default_macos_config(),
            TranslationMode::SoftTlb,
            &m,
            0,
        )?;
        let check = |vm: &Interpreter<&GuestMemoryManager>, hint, count, remaining| {
            let cache = vm.cache.as_ref().unwrap();
            assert_eq!(cache.local.occupied + cache.global.occupied != 0, hint);
            assert_eq!(vm.stats.tlb_invalidations, count);
            assert_eq!(cache.local.occupied + cache.global.occupied, remaining);
            for table in [&cache.local, &cache.global] {
                let ways = table.sets.iter().flat_map(|s| s.ways.iter().flatten());
                assert_eq!(ways.count(), table.occupied);
            }
        };
        for kind in [All, Asid, Va, AllAsidsVa] {
            vm.invalidate(kind, 0);
            check(&vm, false, 0, 0);
        }
        fill(&mut vm, 0x1000, 1, false);
        fill(&mut vm, 0x1000, 2, false);
        fill(&mut vm, 0x1000, 4, true);
        fill(&mut vm, 0x2000, 2, false);
        fill(&mut vm, 0x2000, 3, false);
        check(&vm, true, 0, 5);
        vm.invalidate(Asid, 1 << 48);
        check(&vm, true, 1, 4);
        vm.invalidate(Va, (3 << 48) | 1); // global only
        check(&vm, true, 2, 3);
        vm.invalidate(Va, (2 << 48) | 1);
        check(&vm, true, 3, 2);
        vm.invalidate(AllAsidsVa, 2);
        check(&vm, false, 5, 0);
        vm.invalidate_all();
        check(&vm, false, 5, 0);
        fill(&mut vm, 0x3000, 4, true);
        fill(&mut vm, 0x4000, 4, false);
        vm.invalidate_all();
        vm.invalidate_all();
        check(&vm, false, 7, 0);
        fill(&mut vm, 0x5000, 1, false);
        vm.set_pan(true);
        vm.set_pan(true);
        check(&vm, true, 7, 1);
        vm.set_pan(false);
        check(&vm, true, 7, 1);
        Ok(())
    }
}
