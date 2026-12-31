//! Four ways per set. Each entry covers one *guest* granule even for block mappings.
use crate::{AccessKind, ExecutionStats, Interpreter, Invalidate};
use vmm_contracts::VmmError;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Tag {
    pub page: u64,
    pub shift: u8,
    pub asid: u16,
    pub el: u8,
}

#[derive(Clone, Copy)]
pub(crate) struct Mapping {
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

struct Table {
    sets: Vec<Set>,
    occupied: usize,
}

impl Table {
    fn new(count: usize) -> Result<Self, VmmError> {
        let mut sets = Vec::new();
        sets.try_reserve_exact(count)
            .map_err(|e| VmmError::InvalidConfig(e.to_string()))?;
        sets.resize(count, Set::default());
        Ok(Self { sets, occupied: 0 })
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
        if let Some(old) = set.ways.iter_mut().flatten().find(|e| e.tag == entry.tag) {
            *old = entry;
            return;
        }
        let slot = set
            .ways
            .iter()
            .position(Option::is_none)
            .unwrap_or(set.victim);
        self.occupied += usize::from(set.ways[slot].is_none());
        set.ways[slot] = Some(entry);
        set.victim = (slot + 1) % set.ways.len();
    }

    fn invalidate(&mut self, kind: Invalidate, va: u64, asid: u16) -> u64 {
        if self.occupied == 0 {
            return 0;
        }
        let before = self.occupied;
        for slot in self.sets.iter_mut().flat_map(|set| &mut set.ways) {
            let Some(entry) = slot else {
                continue;
            };
            let tag = entry.tag;
            let same_va = || {
                let shift = match entry.mapping.level {
                    1 => 30,
                    2 => 2 * tag.shift - 3,
                    _ => tag.shift,
                };
                va >> shift == (tag.page & 0x00ff_ffff_ffff_ffff) >> shift
            };
            if match kind {
                Invalidate::All => true,
                Invalidate::Asid => tag.asid == asid && !entry.mapping.global,
                Invalidate::Va => (entry.mapping.global || tag.asid == asid) && same_va(),
                Invalidate::AllAsidsVa => same_va(),
            } {
                *slot = None;
                self.occupied -= 1;
                if self.occupied == 0 {
                    break;
                }
            }
        }
        (before - self.occupied) as u64
    }
}

pub(crate) struct SoftTlb {
    global: Table,
    local: Table,
}

impl SoftTlb {
    pub fn new(entries: u32) -> Result<Self, VmmError> {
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

    pub fn insert(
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
}

impl<P> Interpreter<P> {
    pub(crate) fn invalidate(&mut self, kind: Invalidate, operand: u64) {
        let Some(cache) = &mut self.cache else {
            return;
        };
        let asid = self.cpu.sys.asid(operand);
        // Xt[43:0] represents VA[55:12]. Ignore the optional TTL hint.
        let va = (operand << 12) & 0x00ff_ffff_ffff_ffff;
        self.stats.tlb_invalidations += cache.local.invalidate(kind, va, asid);
        if kind != Invalidate::Asid {
            self.stats.tlb_invalidations += cache.global.invalidate(kind, va, asid);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Arm64Machine, Arm64MachineConfig, TranslationMode, platform::RAM_BASE};

    const PAGE: Tag = Tag {
        page: 0x4000,
        shift: 12,
        asid: 0,
        el: 1,
    };

    fn fill(vm: &mut Interpreter<Arm64Machine>, page: u64, asid: u16, global: bool) {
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
        assert_eq!(cache.local.invalidate(Invalidate::Asid, 0, tag.asid), 1);
        assert!(cache.lookup(tag, AccessKind::Fetch, &mut stats).is_none());
        Ok(())
    }

    #[test]
    fn targeted_va_obeys_block_size_and_ignores_ttl() -> Result<(), VmmError> {
        let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20))?;
        let mut vm = Interpreter::new(m.config().exec_config, TranslationMode::SoftTlb, m, 0)?;
        for (level, shift, bits) in [(1, 12, 30), (2, 12, 21), (2, 14, 25), (3, 14, 14)] {
            let tag = Tag {
                page: 0xffff_ff80_0000_0000,
                shift,
                el: 1,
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
        let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20))?;
        let mut vm = Interpreter::new(m.config().exec_config, TranslationMode::SoftTlb, m, 0)?;
        let check = |vm: &Interpreter<Arm64Machine>, hint, count, remaining| {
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
        vm.set_pan(true); // one translation plus the PAN transition
        vm.set_pan(true);
        check(&vm, false, 9, 0);
        vm.set_pan(false);
        check(&vm, false, 10, 0);
        Ok(())
    }
}
