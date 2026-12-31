use super::abi::{ARG, CTX, ENTRY, PC, SLOW};
use super::compile::Block;
use super::emit::x64::{Encoder, Reg, Rel32};
use super::tlb::banks::FastTlbBanks;
use fyrun_host::DualMappedCodeRegion;
use fyrun_types::VmmError;
#[path = "cache_hash.rs"]
mod cache_hash;
use cache_hash::{FxMap, FxSet};
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// One executable arena per machine session. Readers pin all RX addresses
/// and edges through native return. Only writers may patch or reuse storage.
pub struct SharedCodeCache(RwLock<Cache>);

impl SharedCodeCache {
    pub fn new(size: usize) -> Result<Self, VmmError> {
        Ok(Self(RwLock::new(Cache::new(size)?)))
    }

    fn poisoned() -> VmmError {
        VmmError::Device("JIT code cache lock poisoned".into())
    }

    fn read(&self) -> Result<RwLockReadGuard<'_, Cache>, VmmError> {
        self.0.read().map_err(|_| Self::poisoned())
    }

    fn write(&self) -> Result<RwLockWriteGuard<'_, Cache>, VmmError> {
        self.0.write().map_err(|_| Self::poisoned())
    }

    /// Discard translated blocks before the machine starts its next run.
    pub fn reset_for_run(&self) -> Result<(), VmmError> {
        self.write()?.clear();
        Ok(())
    }
}

pub(super) enum CodeCache {
    Private(Box<Cache>),
    Shared(Arc<SharedCodeCache>),
}

pub(super) enum CacheRef<'a> {
    Private(&'a Cache),
    Shared(RwLockReadGuard<'a, Cache>),
}

impl Deref for CacheRef<'_> {
    type Target = Cache;

    fn deref(&self) -> &Cache {
        match self {
            Self::Private(cache) => cache,
            Self::Shared(guard) => guard,
        }
    }
}

pub(super) enum CacheMut<'a> {
    Private(&'a mut Cache),
    Shared(RwLockWriteGuard<'a, Cache>),
}

impl Deref for CacheMut<'_> {
    type Target = Cache;

    fn deref(&self) -> &Cache {
        match self {
            Self::Private(cache) => cache,
            Self::Shared(guard) => guard,
        }
    }
}

impl DerefMut for CacheMut<'_> {
    fn deref_mut(&mut self) -> &mut Cache {
        match self {
            Self::Private(cache) => cache,
            Self::Shared(guard) => guard,
        }
    }
}

impl CacheMut<'_> {
    // A private arena has no cursor replay. Invalidate its local targets
    // immediately, before an evicted RX address can be reused.
    pub(super) fn invalidate_targets(&self, fast: &mut FastTlbBanks) {
        if matches!(self, Self::Private(_)) {
            fast.clear_all_ibtc();
            fast.clear_all_ibtc_ctx();
        }
    }

    pub(super) fn publish_and_protect(
        &mut self,
        key: Key,
        block: &mut Block,
        fast: &mut FastTlbBanks,
    ) -> Result<(), VmmError> {
        let (_, new_page) = self.publish(key, block)?;
        if new_page {
            match self {
                Self::Private(_) => fast.evict_physical_page_all(key.physical_page),
                Self::Shared(cache) if key.limit == 64 || key.probe => {
                    cache.published_pages.push(key.physical_page)
                }
                Self::Shared(_) => {}
            }
        }
        Ok(())
    }
}

impl CodeCache {
    #[inline]
    pub(super) fn read(&self) -> Result<CacheRef<'_>, VmmError> {
        match self {
            Self::Private(cache) => Ok(CacheRef::Private(cache)),
            Self::Shared(shared) => shared.read().map(CacheRef::Shared),
        }
    }

    pub(super) fn write(&mut self) -> Result<CacheMut<'_>, VmmError> {
        match self {
            Self::Private(cache) => Ok(CacheMut::Private(cache)),
            Self::Shared(shared) => shared.write().map(CacheMut::Shared),
        }
    }

    pub(super) fn has_peers(&self) -> bool {
        matches!(self, Self::Shared(shared) if Arc::strong_count(shared) > 1)
    }

    // Infallible slow-step callbacks must fail closed on poison. Poison is
    // permanent and reported at the next fallible execution boundary.
    pub(super) fn check_health(&self) -> Result<(), VmmError> {
        if matches!(self, Self::Shared(shared) if shared.0.is_poisoned()) {
            Err(SharedCodeCache::poisoned())
        } else {
            Ok(())
        }
    }

    pub(super) fn has_code(&self, pa: u64, mask: u64) -> bool {
        match self.read() {
            Ok(cache) => cache.has_code(pa, mask),
            Err(_) => true,
        }
    }
}

#[derive(Default)]
pub(super) struct CacheCursor {
    seen_cache_epoch: u64,
    seen_evict_seq: u64,
    seen_pages: usize,
    seen_tail: u64,
}

impl CacheCursor {
    pub fn sync(&mut self, cache: &Cache, fast: &mut FastTlbBanks) {
        if self.seen_cache_epoch != cache.epoch || self.seen_evict_seq != cache.evict_seq {
            // Clearing context tags alone leaves the actual RX targets live.
            fast.clear_all_ibtc();
            fast.clear_all_ibtc_ctx();
            if self.seen_cache_epoch != cache.epoch {
                self.seen_pages = 0;
            }
            self.seen_cache_epoch = cache.epoch;
            self.seen_evict_seq = cache.evict_seq;
        }
        // A peer may have published code over a writable data translation
        // in any ASID bank since this CPU last entered native code.
        for &page in &cache.published_pages[self.seen_pages..] {
            fast.evict_physical_page_all(page);
        }
        self.seen_pages = cache.published_pages.len();
        if self.seen_tail != cache.tail_seq {
            if let Some(tail) = &cache.tail {
                fast.evict_physical_page_all(tail.key.physical_page);
            }
            self.seen_tail = cache.tail_seq;
        }
    }
}

#[derive(Clone, Copy, Hash, Eq, PartialEq)]
pub struct Key {
    pub pc: u64,
    pub physical_page: u64,
    pub context: super::engine::IbtcContext,
    pub epoch: u64,
    pub limit: u8,
    pub baseline: bool,
    pub probe: bool,
}

#[derive(Clone, Copy)]
pub struct EntryPoint {
    pub body: usize,
    pub count: u32,
    store_mode_independent: bool,
}

// One unlinked prefix in the free gap. Either allocation frontier may
// overwrite it. No entries, direct edges or IBTC slots point here.
pub(super) struct Tail {
    key: Key,
    entry: EntryPoint,
    range: std::ops::Range<usize>,
    variable: bool,
}

pub struct Cache {
    pub arena: DualMappedCodeRegion,
    pub shared_enter: usize,
    pub shared_leave: usize,
    stub_end: usize,
    shared_ibtc_miss: usize,
    shared_retry: usize,
    hot_used: usize,
    cold_used: usize,
    tail: Option<Tail>,
    tail_seq: u64,
    pub epoch: u64,
    pub evict_seq: u64,
    published_pages: Vec<u64>,
    entries: FxMap<Key, EntryPoint>,
    // Most cold targets have one forward edge. Keep it inline until linked.
    incoming: FxMap<Key, (Rel32, Vec<Rel32>)>,
    granule_keys: FxMap<u64, Vec<Key>>,
    granule_incoming: FxMap<u64, Vec<Key>>,
    pages: FxSet<u64>,
    dirty_code_pages: FxSet<u64>,
}

impl Cache {
    pub fn new(size: usize) -> Result<Self, VmmError> {
        if size > i32::MAX as usize {
            return Err(VmmError::InvalidConfig(
                "Tier 1 arena exceeds rel32 reach".into(),
            ));
        }
        let mut stubs = Encoder::default();
        let shared_enter = stubs.label();
        stubs.mov(CTX, ARG, true);
        stubs.save_host();
        stubs.load(Reg::Ax, CTX, ENTRY, 8, false);
        stubs.jmp_reg(Reg::Ax);
        while stubs.label() & 15 != 0 {
            stubs.bytes.push(0x90);
        }
        // Retry, PC-only exits and IBTC misses fall through to the same leave.
        let shared_retry = stubs.label();
        stubs.store(CTX, SLOW, Reg::Dx, 8);
        let shared_ibtc_miss = stubs.label();
        stubs.store(CTX, PC, Reg::Ax, 8);
        let shared_leave = stubs.label();
        stubs.leave();
        let stub_end = stubs.label();
        if size <= stub_end {
            return Err(VmmError::InvalidConfig(
                "Tier 1 arena too small for shared stubs".into(),
            ));
        }
        let mut arena = DualMappedCodeRegion::new(size)?;
        arena.write_code(0, &stubs.bytes)?;
        Ok(Self {
            arena,
            shared_enter,
            shared_leave,
            stub_end,
            shared_ibtc_miss,
            shared_retry,
            hot_used: stub_end,
            cold_used: size,
            tail: None,
            tail_seq: 0,
            epoch: 0,
            evict_seq: 0,
            published_pages: Vec::new(),
            entries: FxMap::default(),
            incoming: FxMap::default(),
            granule_keys: FxMap::default(),
            granule_incoming: FxMap::default(),
            pages: FxSet::default(),
            dirty_code_pages: FxSet::default(),
        })
    }
    pub fn reset(&mut self, stats: &mut super::JitStats) {
        stats.cache_flushes += u64::from(!self.entries.is_empty() || self.tail.is_some());
        self.clear();
    }
    fn clear(&mut self) {
        self.hot_used = self.stub_end;
        self.cold_used = self.arena.len();
        self.tail = None;
        self.epoch = self.epoch.wrapping_add(1);
        self.evict_seq = self.evict_seq.wrapping_add(1);
        self.published_pages.clear();
        self.entries.clear();
        self.incoming.clear();
        self.granule_keys.clear();
        self.granule_incoming.clear();
        self.pages.clear();
        self.dirty_code_pages.clear();
    }
    /// Evicts all compiled blocks inside the 16 KiB physical granule containing `pa`
    /// so no surviving intra-granule `Rel32` edge can target evicted code.
    /// Returns `true` when an active compiled (or recently write-evicted) page was invalidated.
    pub fn evict_granule(
        &mut self,
        pa: u64,
        from_write: bool,
        stats: &mut super::JitStats,
    ) -> bool {
        let page = pa & !4095;
        let has_page = self.has_code(page, !4095);
        let was_dirty = !from_write && self.dirty_code_pages.remove(&page);
        if !has_page && !was_dirty {
            return false;
        }
        let granule = pa & !16383;
        let mut evicted = self
            .tail
            .take_if(|t| t.key.physical_page & !16383 == granule)
            .is_some();
        if let Some(keys) = self.granule_keys.remove(&granule) {
            for key in keys {
                evicted |= self.entries.remove(&key).is_some();
                self.incoming.remove(&key);
            }
        }
        if let Some(keys) = self.granule_incoming.remove(&granule) {
            for key in keys {
                self.incoming.remove(&key);
            }
        }
        for sub in 0..4u64 {
            let sub_page = granule + (sub << 12);
            self.pages.remove(&sub_page);
            if !from_write {
                self.dirty_code_pages.remove(&sub_page);
            }
        }
        if from_write && has_page {
            self.dirty_code_pages.insert(page);
        }
        if evicted || was_dirty {
            self.evict_seq = self.evict_seq.wrapping_add(1);
            stats.cache_flushes += 1;
            true
        } else {
            false
        }
    }
    /// Prefer a complete block that fits. On a miss retain the requested compile limit.
    pub fn lookup_budget(&self, key: Key) -> (Key, Option<EntryPoint>) {
        let key = Key {
            epoch: self.epoch,
            ..key
        };
        let full = Key { limit: 64, ..key };
        let hit = self.lookup(full);
        if key.limit == 64 || hit.is_some_and(|e| e.count <= u32::from(key.limit)) {
            (full, hit)
        } else {
            let hit = if key.probe {
                self.lookup(key)
            } else {
                self.prefix(key)
                    .filter(|t| t.variable || t.key.limit == key.limit)
                    .map(|t| t.entry)
            };
            (key, hit)
        }
    }
    pub fn prefix(&self, mut key: Key) -> Option<&Tail> {
        let tail = self.tail.as_ref()?;
        key.limit = tail.key.limit;
        (key == tail.key).then_some(tail)
    }
    pub fn persistent_page(&self, page: u64) -> bool {
        self.pages.contains(&page)
    }
    fn lookup(&self, mut key: Key) -> Option<EntryPoint> {
        let hit = self.entries.get(&key).copied();
        if hit.is_some() || !key.context.smp || key.probe {
            return hit;
        }
        key.context.mode.lockfree_smp_store ^= true;
        self.entries
            .get(&key)
            .copied()
            .filter(|e| e.store_mode_independent)
    }
    pub fn has_code(&self, pa: u64, mask: u64) -> bool {
        self.tail
            .as_ref()
            .is_some_and(|t| t.key.physical_page & mask == pa)
            || (0..=!mask >> 12).any(|i| self.pages.contains(&(pa + (i << 12))))
    }
    pub fn capacity(&self) -> usize {
        self.arena.len().saturating_sub(self.stub_end)
    }
    pub fn fits(&self, size: usize) -> bool {
        size <= self.cold_used.saturating_sub(self.hot_used)
    }
    fn patch(&mut self, at: Rel32, target: EntryPoint) -> Result<(), VmmError> {
        // write_code fences and flushes precisely the patched RX displacement.
        self.arena
            .write_code(at.0, &at.displacement(target.body)?)?;
        Ok(())
    }
    fn publish(&mut self, key: Key, block: &mut Block) -> Result<(EntryPoint, bool), VmmError> {
        let total = block.code.bytes.len();
        let hot_len = block.hot_len;
        if !self.fits(total) || hot_len >= total || block.body >= hot_len {
            return Err(VmmError::InvalidConfig(
                "invalid or oversized JIT block".into(),
            ));
        }
        let transient = !key.probe && key.limit < 64;
        let (hot_start, cold_start) = if transient {
            let start = self.hot_used + (self.cold_used - self.hot_used - total) / 2;
            (start, start + hot_len)
        } else {
            (self.hot_used, self.cold_used - (total - hot_len))
        };
        let code = &mut block.code;
        code.relocate(
            hot_len,
            hot_start,
            cold_start,
            self.shared_leave,
            self.shared_ibtc_miss,
            self.shared_retry,
        )?;
        let (hot, cold) = code.bytes.split_at(hot_len);
        self.arena.write_code(hot_start, hot)?;
        self.arena.write_code(cold_start, cold)?;
        let entry = EntryPoint {
            body: hot_start + block.body,
            store_mode_independent: block.store_mode_independent,
            count: if block.variable {
                1
            } else {
                block.lowered_insns
            },
        };
        self.dirty_code_pages.remove(&key.physical_page);
        if transient {
            let new_page = !self.has_code(key.physical_page, !4095);
            self.tail_seq = self.tail_seq.wrapping_add(1);
            self.tail = Some(Tail {
                key,
                entry,
                range: hot_start..hot_start + total,
                variable: block.variable,
            });
            return Ok((entry, new_page));
        }
        self.hot_used += hot_len;
        self.cold_used = cold_start;
        self.tail
            .take_if(|t| t.range.start < self.hot_used || t.range.end > self.cold_used);
        if self.entries.insert(key, entry).is_none() {
            self.granule_keys
                .entry(key.physical_page & !16383)
                .or_default()
                .push(key);
        }
        if let Some((first, sources)) = self.incoming.remove(&key) {
            self.patch(first, entry)?;
            for at in sources {
                self.patch(at, entry)?;
            }
        }
        let chain_shift = if key.context.mmu {
            key.context.layout.shift(key.pc)
        } else {
            12
        };
        let granule_mask = u64::MAX << chain_shift;
        for &(local, pc) in &block.edges {
            // Staying in the active guest VA granule (4 KiB or 16 KiB) preserves
            // contiguous PA and execution rights until the next side exit.
            if pc >> chain_shift != key.pc >> chain_shift {
                continue;
            }
            let target_pa_page =
                (key.physical_page & granule_mask) | ((pc & !granule_mask) & !4095);
            let target = Key {
                pc,
                physical_page: target_pa_page,
                ..key
            };
            let at = Rel32(hot_start + local.0);
            if let Some(dest) = self.lookup(target) {
                self.patch(at, dest)?;
            } else {
                use std::collections::hash_map::Entry;
                match self.incoming.entry(target) {
                    Entry::Vacant(slot) => {
                        slot.insert((at, Vec::new()));
                        self.granule_incoming
                            .entry(target_pa_page & !16383)
                            .or_default()
                            .push(target);
                    }
                    Entry::Occupied(mut slot) => slot.get_mut().1.push(at),
                }
            }
        }
        let new_page = self.pages.insert(key.physical_page);
        Ok((entry, new_page))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{compile::compile, tlb::Layout};

    fn key(pc: u64, layout: Layout) -> Key {
        let (context, _) = crate::lower::sys::make_exec_ctx(
            &fyrun_arm64::CpuState::default(),
            layout,
            fyrun_arm64::PauthPolicy::NullCompat,
            false,
            crate::CntvctFastPath::Slow,
            false,
            false,
            (false, false, false),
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
        assert_eq!(block.code.ibtc_miss_sites.len(), 2);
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
                assert!(site.0 + 4 <= block.hot_len && *target >= block.hot_len);
            }
            assert!(!code.pc_leave_sites.is_empty());
            assert!(
                code.pc_leave_sites
                    .iter()
                    .all(|(s, _)| s.0 >= block.hot_len)
            );
            assert_eq!(
                block.code.ibtc_miss_sites.len(),
                if pc == 32 || pc == 4096 { 2 } else { 0 }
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
}
