use super::{Bail, Tier1JitEngine};
use crate::cache::{CacheRef, CodeCache, Key};
use crate::lower::mem::StoreGuard;
use crate::probe::{MissCompiler, Simd};
use crate::ram::{CodeWindows, JitPlatform, RamExt};
use crate::tlb::banks::fetch_page_attrs;
use crate::trampoline::{self, TrampolineArgs};
use fyrun_types::VmmError;

pub(super) enum Dispatch {
    Native(trampoline::Return, StoreGuard),
    Bail(Bail),
}

impl<P: JitPlatform> Tier1JitEngine<P> {
    pub(super) fn dispatch<const WATCH: bool>(
        &mut self,
        budget: u64,
    ) -> Result<Dispatch, VmmError> {
        self.sync_remote_coherence();
        let observed_epoch = self.remote_tlbi_epoch;
        let pc = self.vm.state().pc;
        if pc & 3 != 0 {
            return Ok(Dispatch::Bail(Bail::FetchOrWindow));
        }
        let layout = self.layout();
        let refills = self.vm.stats().tlb_refills;
        let Some(pa) = self.vm.translate_fetch(pc)? else {
            return Ok(Dispatch::Bail(Bail::FetchOrWindow));
        };
        if self
            .tlbi_sync
            .as_ref()
            .is_some_and(|(h, _)| h.epoch() != observed_epoch)
        {
            self.sync_remote_coherence();
            return Ok(Dispatch::Bail(Bail::TlbiEpochChanged));
        }
        self.fast.select(self.vm.state());
        if self.vm.stats().tlb_refills != refills {
            self.fast.invalidate_if_pa_conflict(layout, pc, pa);
            self.fast.invalidate_ibtc_pc(pc);
        }
        let smp_mode = self.vm.platform().is_smp();
        let has_tlbi = self.tlbi_sync.is_some();
        let policy = self.vm.pauth_policy();
        self.refresh_pauth_layouts();
        let (mut ctx, mut timer) = self.exec_ctx(layout, smp_mode, false, WATCH);
        let mut borrow = self.vm.native_entry();
        let Some(mut ram) = borrow.platform.ram() else {
            return Ok(Dispatch::Bail(Bail::FetchOrWindow));
        };
        let mut fw = borrow.platform.firmware_ram();
        if borrow.platform.is_smp() != smp_mode {
            self.reset_changed_context();
            return Ok(Dispatch::Bail(Bail::FetchOrWindow));
        }
        let windows = CodeWindows::new(&ram, fw.as_ref());
        let fw_ptr = ram.extra_code_pointer(fw.as_mut());
        if !windows.contains_fetch(pa) {
            return Ok(Dispatch::Bail(Bail::FetchOrWindow));
        }
        if self.window != Some(windows.primary)
            || self.fw_window != windows.secondary
            || self.fw_ptr != fw_ptr
        {
            if !self.cache.has_peers() {
                self.cache.write()?.reset(&mut self.stats);
            }
            self.fast.clear_all();
            self.fast.select(borrow.cpu);
            (self.window, self.fw_window, self.fw_ptr) =
                (Some(windows.primary), windows.secondary, fw_ptr);
        }
        self.fast
            .bind(borrow.cpu, smp_mode, &mut ram, &mut self.stats);
        // Acquire the cache before announcing fast-native residency. A guarded
        // reader performing an exclusive load may wait for all residents to exit.
        let mut guard = self.cache.read()?;
        let mut fast_guard = (smp_mode && has_tlbi)
            .then(|| self.monitor.try_enter_fast_native(usize::from(borrow.vcpu)))
            .flatten();
        ctx.mode.lockfree_smp_store = fast_guard.is_some();
        let (mut key, mut hit) = guard.lookup_budget(Key {
            pc,
            physical_page: pa & !4095,
            context: ctx,
            epoch: guard.epoch,
            baseline: self.simd == Simd::default(),
            probe: false,
            limit: budget.min(64) as u8,
        });
        let mut second_lookup_hit = false;
        if hit.is_none() && smp_mode && key.context.mode.lockfree_smp_store {
            // Only a leading LDXR/STXR requires guarded entry even without a
            // reservation. Keep the cache and RAM pinned across both lookups.
            let mut guarded_key = key;
            guarded_key.context.mode.lockfree_smp_store = false;
            let (guarded_key, guarded_hit) = guard.lookup_budget(guarded_key);
            if let Some(entry) = guarded_hit.filter(|e| e.head_exclusive) {
                fast_guard = None;
                second_lookup_hit = true;
                (key, hit) = (guarded_key, Some(entry));
            }
        }
        let (key, entry) = if let Some(hit) = hit {
            (key, hit)
        } else {
            // A transient prefix can disappear without an eviction sequence
            // change. Only persistent pages allow skipping RAM revalidation.
            let protected = match &guard {
                CacheRef::Shared(cache) if cache.persistent_page(key.physical_page) => {
                    Some(cache.evict_seq)
                }
                _ => None,
            };
            drop(fast_guard);
            drop(guard);
            let fetch = crate::inline_block::Fetch::new(
                &ram,
                fw.as_ref(),
                pa,
                !WATCH && key.limit == 64,
                std::mem::take(&mut self.fetch_words),
            )?;
            if fetch.tail().is_empty() {
                self.fetch_words = fetch.words;
                return Ok(Dispatch::Bail(Bail::FetchOrWindow));
            }
            let pinned = matches!(self.cache, CodeCache::Private(_)).then_some((ram, fw));
            let result = MissCompiler {
                cache: &mut self.cache,
                fast: &mut self.fast,
                stats: &mut self.stats,
                scratch: &mut self.scratch,
                validation_words: &mut self.validation_words,
                capacity: self.capacity,
                simd: self.simd,
                policy,
                trace: WATCH.then_some(self.trace.as_deref()).flatten(),
            }
            .resolve_miss(
                &fetch,
                key,
                protected,
                &mut timer,
                (borrow.cpu, borrow.platform),
            );
            self.fetch_words = fetch.words;
            let (key, published, hit) = result?;
            second_lookup_hit = hit;
            let (key, entry) = if let Some(pinned) = pinned {
                let Some(entry) = published else {
                    return Ok(Dispatch::Bail(Bail::PublishOrLookupMiss));
                };
                if borrow.platform.is_smp() != smp_mode {
                    self.reset_changed_context();
                    return Ok(Dispatch::Bail(Bail::FetchOrWindow));
                }
                // RAM stays pinned through native return. Publishing evicts writable
                // translations; recycling the arena clears jump targets only.
                let CodeCache::Private(cache) = &self.cache else {
                    unreachable!()
                };
                guard = CacheRef::Private(cache);
                (ram, fw) = pinned;
                (key, entry)
            } else {
                borrow = self.vm.native_entry();
                let (Some(mut r2), mut fw2) =
                    (borrow.platform.ram(), borrow.platform.firmware_ram())
                else {
                    return Ok(Dispatch::Bail(Bail::FetchOrWindow));
                };
                let (w2, f2, s2) = (
                    CodeWindows::new(&r2, fw2.as_ref()),
                    r2.extra_code_pointer(fw2.as_mut()),
                    borrow.platform.is_smp(),
                );
                if s2 != smp_mode
                    || self.window != Some(w2.primary)
                    || self.fw_window != w2.secondary
                    || self.fw_ptr != f2
                    || !w2.contains_fetch(pa)
                {
                    self.reset_changed_context();
                    (self.window, self.fw_window, self.fw_ptr) =
                        (Some(w2.primary), w2.secondary, f2);
                    return Ok(Dispatch::Bail(Bail::FetchOrWindow));
                }
                self.fast
                    .bind(borrow.cpu, smp_mode, &mut r2, &mut self.stats);
                (ram, fw) = (r2, fw2);
                // Publication released the writer. Re-resolve under the execution
                // guard: a peer may already have recycled the entire arena.
                guard = self.cache.read()?;
                let (key, Some(entry)) = guard.lookup_budget(key) else {
                    return Ok(Dispatch::Bail(Bail::PublishOrLookupMiss));
                };
                (key, entry)
            };
            fast_guard = key
                .context
                .mode
                .lockfree_smp_store
                .then(|| self.monitor.try_enter_fast_native(usize::from(borrow.vcpu)))
                .flatten();
            if key.context.mode.lockfree_smp_store && fast_guard.is_none() {
                return Ok(Dispatch::Bail(Bail::FastNativeLost));
            }
            (key, entry)
        };
        if self
            .tlbi_sync
            .as_ref()
            .is_some_and(|(h, _)| h.epoch() != observed_epoch)
        {
            return Ok(Dispatch::Bail(Bail::TlbiEpochChanged));
        }
        if let CacheRef::Shared(cache) = &guard {
            self.cursor.sync(cache, &mut self.fast);
        }
        let initially_lockfree = ctx.mode.lockfree_smp_store;
        let ctx = key.context;
        let excl_active = Self::sample_up_excl_active(smp_mode, &self.up_active, &self.monitor);
        let target = guard.arena.rx_ptr().wrapping_add(entry.body) as u64;
        let guarded = smp_mode && !ctx.mode.lockfree_smp_store;
        // head_exclusive only affects entry selection. Both guarded sources use
        // StoreGuard::Smp and the same monitor ABI, without a FastNativeGuard.
        if guarded {
            self.fast.sync_guarded_ibtc(ctx);
            if key.limit == 64 && !self.fast.guarded_ibtc_matches(pc, target) {
                let (global, is_block) = fetch_page_attrs(borrow.soft, borrow.cpu, pc, layout);
                self.fast
                    .install_guarded_ibtc(ctx, pc, target, global, is_block);
            }
        } else {
            self.fast.sync_active_ibtc_ctx(ctx);
            if key.limit == 64 && !self.fast.active_ibtc_matches(pc, target) {
                let (global, is_block) = fetch_page_attrs(borrow.soft, borrow.cpu, pc, layout);
                self.fast.install_ibtc(ctx, pc, target, global, is_block);
            }
        }
        #[cfg(test)]
        if let Some(hook) = &mut self.before_native {
            hook();
        }
        let ret = trampoline::enter(
            &guard,
            entry,
            &mut self.jit_ctx,
            &mut self.v_in_jit,
            borrow.cpu,
            &mut self.qarma,
            TrampolineArgs {
                timer,
                stats: borrow.stats,
                soft: borrow.soft,
                traced: borrow.traced,
                core_regs: ctx.mode.core_regs,
                vcpu: borrow.vcpu,
                budget,
                fast: &mut self.fast,
                smp: smp_mode,
                excl_active,
                ram,
                irq_pending: &self.irq_flag,
                isr_pending: &self.isr_flag,
                monitor: &self.monitor,
                tlbi_epoch: self
                    .tlbi_sync
                    .as_ref()
                    .map(|(_, flag)| (flag.as_ref(), observed_epoch)),
                policy,
                context: ctx,
                pauth_layouts: &self.pauth_layouts,
            },
        );
        drop(guard);
        drop(fast_guard);
        let _ = &fw;
        if guarded
            && has_tlbi
            && self.profiling
            && let Some(profile) = &mut self.profile
        {
            let sources = &mut profile.guarded_source_counts;
            if initially_lockfree {
                sources[1] += 1;
                // A second lookup hit is a subset of successful re-keyed entries.
                sources[2] += u64::from(second_lookup_hit);
            } else {
                sources[0] += 1;
            }
        }
        Ok(Dispatch::Native(
            ret,
            StoreGuard::from_mode(smp_mode, ctx.mode.lockfree_smp_store),
        ))
    }
}
