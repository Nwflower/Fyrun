//! Shared JIT coherence/publication helpers and guarded GPR/XMM ABI probe.
use super::abi::IbtcContext;
use super::cache::{CacheMut, CacheRef, CodeCache, EntryPoint, Key};
use super::compile::{BlockInput, CompileConfig, CompileScratch, compile_until};
use super::engine::Tier1JitEngine;
use super::inline_block::Fetch;
use super::lower::sys::{fp_sysreg_offset, make_exec_ctx};
use super::ram::{CodeWindows, JitPlatform, RamExt};
use super::tlb::banks::FastTlbBanks;
use super::trampoline::{self, TrampolineArgs};
use fyrun_arm64::{CpuState, El0Trace, Invalidate, PauthPolicy};
use fyrun_types::VmmError;

pub(super) use super::abi::EncoderFeatures as Simd;

fn head_exclusive(word: u32) -> bool {
    word & (1 << 23) == 0
        && matches!(
            fyrun_arm64::decode(word),
            Ok(fyrun_arm64::Instruction::Exclusive(_))
        )
}

// Loads, translation-only cache probes, local FP sysregs and computations with no patched successors.
// Indirect branches use the caller's store-mode-specific IBTC.
pub(super) fn store_mode_independent(ir: &super::ir::Ir) -> bool {
    use fyrun_arm64::Instruction::{Branch, Dc, Hvc, Ic, IntExt, Integer, Nop, System};
    ir.nodes.iter().all(|node| match node.insn {
        Ok(Integer { .. } | IntExt(_) | Nop | Branch { .. } | Dc { .. } | Hvc(0) | Ic { .. }) => {
            true
        }
        Ok(System { read, register, .. }) => fp_sysreg_offset(read, register).is_some(),
        _ => {
            node.access.is_some_and(|a| a.transfer.load)
                || node
                    .extended
                    .is_some_and(|e| e.access.transfer.vector && e.access.transfer.load)
        }
    })
}

#[derive(PartialEq, Eq)]
pub(super) enum Invalidation {
    None,
    Skipped,
    Fast,
    Page,
    Full,
}

impl<P: JitPlatform> Tier1JitEngine<P> {
    /// Synchronizes SoftTLB and JIT state against the broadcast hub using an
    /// atomic `(events, ic_epoch)` snapshot so targeted `IC IVAU` skips uncompiled
    /// pages while ring wraps with IC changes still fall back to full cache reset.
    pub(super) fn sync_remote_coherence(&mut self) -> Invalidation {
        let Some((hub, _)) = &self.tlbi_sync else {
            return Invalidation::None;
        };
        // Poll the platform through the interpreter first. The JIT independently
        // replays the same broadcasts against its own cursor on the bound hub.
        self.vm.sync_remote_tlbi();
        if self.vm.tlbi_epoch() == self.remote_tlbi_epoch {
            return Invalidation::None;
        }
        use fyrun_arm64::coherence::{CoherenceEvent, TlbiEvents};
        let (mut observed, mut had_events, mut wrapped, mut had_tlbi_all, mut had_ic_all) =
            (false, false, false, false, false);
        let mut ic_pages = Vec::new();
        let mut tlbi_ops: Vec<(Invalidate, u64)> = Vec::new();
        let mut latest_ic = self.remote_ic_epoch;
        for _ in 0..8 {
            if let Some((events, ic_epoch)) = hub.poll_with_ic(&mut self.remote_tlbi_epoch) {
                observed = true;
                latest_ic = ic_epoch;
                match events {
                    TlbiEvents::FlushAll => {
                        (had_events, wrapped, had_tlbi_all) = (true, true, true);
                    }
                    TlbiEvents::List(items) => {
                        had_events |= !items.is_empty();
                        for ev in items {
                            match ev {
                                CoherenceEvent::Tlbi(Invalidate::All, _) => had_tlbi_all = true,
                                CoherenceEvent::Tlbi(kind, operand) if !had_tlbi_all => {
                                    if tlbi_ops.last() != Some(&(kind, operand)) {
                                        if tlbi_ops.len() < 64 {
                                            tlbi_ops.push((kind, operand));
                                        } else {
                                            had_tlbi_all = true;
                                        }
                                    }
                                }
                                CoherenceEvent::Tlbi(..) => {}
                                CoherenceEvent::IcAll => had_ic_all = true,
                                CoherenceEvent::IcPa(pa) if ic_pages.last() != Some(&pa) => {
                                    ic_pages.push(pa);
                                }
                                CoherenceEvent::IcPa(_) => {}
                            }
                        }
                    }
                }
            }
            if self.vm.tlbi_epoch() != self.remote_tlbi_epoch {
                self.vm.sync_remote_tlbi();
            }
            if hub.epoch() == self.remote_tlbi_epoch
                && self.vm.tlbi_epoch() == self.remote_tlbi_epoch
            {
                break;
            }
        }
        if !observed || (!had_events && latest_ic == self.remote_ic_epoch) {
            return Invalidation::None;
        }
        let ic_changed = latest_ic != self.remote_ic_epoch;
        self.remote_ic_epoch = latest_ic;
        if had_ic_all || (wrapped && ic_changed) {
            self.reset_arena();
            return Invalidation::Full;
        }
        let evicted = ic_pages
            .into_iter()
            .fold(false, |acc, pa| acc | self.evict_code_granule(pa, false));
        if had_tlbi_all {
            self.clear_fast();
            Invalidation::Fast
        } else if !tlbi_ops.is_empty() {
            for (kind, operand) in tlbi_ops {
                self.apply_tlbi(kind, operand);
            }
            Invalidation::Page
        } else if evicted {
            Invalidation::Page
        } else {
            Invalidation::Skipped
        }
    }

    pub(super) fn exec_ctx(
        &self,
        layout: super::tlb::Layout,
        smp: bool,
        lockfree_smp_store: bool,
        watch: bool,
    ) -> (
        IbtcContext,
        Option<std::sync::Arc<dyn fyrun_arm64::CounterSource>>,
    ) {
        make_exec_ctx(
            self.vm.state(),
            layout,
            self.vm.pauth_policy(),
            smp,
            self.vm.platform().cntvct_fast_path(),
            self.jit_ctx.pac_hvc.is_some(),
            lockfree_smp_store,
            watch,
            (
                self.irq_flag.is_some(),
                self.tlbi_sync.is_some(),
                P::INLINE_CORE_REGS,
                self.isr_flag.is_some(),
            ),
        )
    }

    pub(super) fn reset_changed_context(&mut self) {
        self.clear_context();
        self.fast.clear_all_ibtc_ctx();
    }

    #[inline]
    pub(super) fn sample_up_excl_active(
        smp: bool,
        up_active: &std::cell::OnceCell<std::sync::Arc<std::sync::atomic::AtomicU32>>,
        monitor: &fyrun_arm64::atomic::ExclusiveMonitor,
    ) -> u32 {
        if smp {
            0
        } else {
            // Watching reservations adds atomic updates. Pure SMP engines never need it.
            up_active
                .get_or_init(|| monitor.active_flag())
                .load(std::sync::atomic::Ordering::SeqCst)
        }
    }
}

pub(super) struct MissCompiler<'a> {
    pub cache: &'a mut CodeCache,
    pub fast: &'a mut FastTlbBanks,
    pub stats: &'a mut super::JitStats,
    pub scratch: &'a mut CompileScratch,
    pub validation_words: &'a mut Vec<u32>,
    pub capacity: usize,
    pub simd: Simd,
    pub policy: PauthPolicy,
    pub trace: Option<&'a El0Trace>,
}

impl MissCompiler<'_> {
    pub(super) fn resolve_miss<P: JitPlatform>(
        &mut self,
        fetch: &Fetch,
        mut key: Key,
        protected: Option<u64>,
        timer: &mut Option<std::sync::Arc<dyn fyrun_arm64::CounterSource>>,
        (cpu, platform): (&CpuState, &P),
    ) -> Result<(Key, Option<EntryPoint>, bool), VmmError> {
        let private = matches!(self.cache, CodeCache::Private(_));
        // A peer reservation can force guarded compilation even on the first visit.
        let exclusive = key.context.smp && head_exclusive(fetch.tail()[0]);
        if key.context.mode.lockfree_smp_store && exclusive {
            // Only a change of execution context invalidates dispatch's negative lookup.
            (key.context, *timer) = make_exec_ctx(
                cpu,
                key.context.layout,
                self.policy,
                key.context.smp,
                platform.cntvct_fast_path(),
                key.context.mode.fast_pac_hvc,
                false,
                key.context.watch,
                (
                    key.context.mode.check_irq,
                    key.context.mode.check_tlbi,
                    P::INLINE_CORE_REGS,
                    key.context.mode.check_isr,
                ),
            );
            let (found_key, entry) = self.cache.read()?.lookup_budget(key);
            if entry.is_some() {
                return Ok(if private {
                    (found_key, entry, true)
                } else {
                    (key, None, true)
                });
            }
        }
        let slice = self.compile_miss(fetch, key)?;
        self.scratch.block.head_exclusive = exclusive;
        let (pa, input) = match fetch.page() {
            Some(page) => (key.physical_page, page),
            None => (key.physical_page | (key.pc & 4095), slice),
        };
        let published = self.publish_block(platform, key, pa, input, protected)?;
        Ok(if private {
            published.map_or((key, None, false), |(key, entry)| (key, Some(entry), false))
        } else {
            (key, None, false)
        })
    }

    fn compile_miss<'a>(&mut self, fetch: &'a Fetch, key: Key) -> Result<&'a [u32], VmmError> {
        let (pc, layout, smp_mode) = (key.pc, key.context.layout, key.context.smp);
        let words = fetch.tail();
        let mut slice = &words[..words.len().min(key.limit as usize)];
        let chain_shift = if key.context.mmu {
            layout.shift(pc)
        } else {
            12
        };
        let start = self.collecting_stats().then(std::time::Instant::now);
        let compile_slice =
            |scratch: &mut super::compile::CompileScratch, input: &[u32], page, variable| {
                compile_until(
                    scratch,
                    BlockInput {
                        pc,
                        words: input,
                        trace: self.trace,
                        page,
                        variable,
                    },
                    CompileConfig {
                        layout,
                        chain_shift,
                        policy: self.policy,
                        simd: self.simd,
                        sys: key.context.mode,
                        physical_page: key.physical_page,
                    },
                    smp_mode,
                )
            };
        compile_slice(self.scratch, slice, fetch.page(), false)?;
        // Keep a one-off prefix cheap. Only a second distinct truncation at
        // this PC justifies guards for every possible short budget.
        if key.limit < 64
            && !self.scratch.block.terminal
            && self.cache.read()?.prefix(key).is_some()
        {
            let extended = &words[..words.len().min(63)];
            compile_slice(self.scratch, extended, None, true)?;
            // Extra checkpoints alone should never force an arena reset.
            if self.cache.read()?.fits(self.scratch.block.code.bytes.len()) {
                slice = extended;
            } else {
                compile_slice(self.scratch, slice, None, false)?;
            }
        }
        if self.scratch.block.code.bytes.len() > self.capacity {
            compile_slice(self.scratch, &slice[..1], None, false)?;
        }
        if let Some(start) = start {
            self.stats.compile_ns += start.elapsed().as_nanos() as u64;
        }
        Ok(slice)
    }

    fn collecting_stats(&self) -> bool {
        cfg!(feature = "jit-stats") || self.scratch.telemetry_enabled
    }

    fn publish_block<P: JitPlatform>(
        &mut self,
        platform: &P,
        mut key: Key,
        pa: u64,
        input: &[u32],
        protected: Option<u64>,
    ) -> Result<Option<(Key, EntryPoint)>, VmmError> {
        // A formerly uncompiled page may still be writable via peer fast TLBs.
        // Pin RAM before locking, then validate that first publication against
        // the original fetch while native writers are excluded.
        let shared = self.cache.has_peers();
        let ram = shared.then(|| platform.ram()).flatten();
        let fw = shared.then(|| platform.firmware_ram()).flatten();
        let mut cache = self.cache.write()?;
        key.epoch = cache.epoch;
        if (matches!(cache, CacheMut::Shared(_)) || key.probe)
            && cache.lookup_budget(key).1.is_some()
        {
            return Ok(None);
        }
        // A shorter terminal path can serve subsequent chains even when an
        // inlined path was too long. Variable prefixes must stay unlinked.
        let block = &self.scratch.block;
        if !key.probe && block.terminal && !block.variable {
            key.limit = 64;
        }
        if shared && protected != Some(cache.evict_seq) {
            let Some(ref ram) = ram else {
                return Ok(None);
            };
            self.validation_words.clear();
            ram.fetch_words(fw.as_ref(), pa, input.len(), self.validation_words)?;
            if self.validation_words.as_slice() != input {
                return Ok(None);
            }
        }
        let total = self.scratch.block.code.bytes.len();
        if !cache.fits(total) {
            cache.reset(self.stats);
            cache.invalidate_targets(self.fast);
            self.stats.arena_resets += 1;
            key.epoch = cache.epoch;
        }
        let entry = cache
            .publish_and_protect(key, &mut self.scratch.block, self.fast)
            .inspect_err(|_| {
                // A failed rel32 patch may have partially modified the arena.
                cache.reset(self.stats);
                cache.invalidate_targets(self.fast);
            })?;
        drop(cache);
        self.stats.compiled_blocks += 1;
        if self.collecting_stats() {
            let hot = self.scratch.block.hot_len;
            self.stats.emitted_code_bytes += total as u64;
            self.stats.emitted_hot_bytes += hot as u64;
            self.stats.emitted_cold_bytes += (total - hot) as u64;
        }
        Ok(Some((key, entry)))
    }
}

impl<P: JitPlatform> Tier1JitEngine<P> {
    /// Executes the current block through a sound single-`asm!` wrapper that verifies
    /// nonvolatile GPRs and `XMM6..XMM15` across a raw native entry. SysV has no
    /// nonvolatile vector registers.
    /// Rejects 0-budget, unaligned, unmapped, empty, slow-only, window-shifted, or 0-retired runs.
    pub fn run_one_block_checking_xmm(&mut self, budget: u64) -> Result<(u64, bool), VmmError> {
        let bad = |msg: &str| VmmError::InvalidConfig(msg.into());
        self.flush_v_from_jit();
        if budget == 0 {
            return Err(bad("XMM probe budget must be non-zero"));
        }
        self.sync_remote_coherence();
        let observed_epoch = self.remote_tlbi_epoch;
        let pc = self.vm.state().pc;
        if pc & 3 != 0 {
            return Err(bad("unaligned PC for XMM probe"));
        }
        let layout = self.layout();
        let pa = self
            .vm
            .translate_fetch(pc)
            .ok()
            .flatten()
            .ok_or_else(|| bad("fetch failed for XMM probe"))?;
        if self
            .tlbi_sync
            .as_ref()
            .is_some_and(|(h, _)| h.epoch() != observed_epoch)
        {
            self.sync_remote_coherence();
            return Err(bad("coherence epoch changed during XMM probe"));
        }
        let smp_mode = self.vm.platform().is_smp();
        let policy = self.vm.pauth_policy();
        let mut ram = self
            .vm
            .platform()
            .ram()
            .ok_or_else(|| bad("RAM unavailable for XMM probe"))?;
        self.fast
            .bind(self.vm.state(), smp_mode, &mut ram, &mut self.stats);
        let mut fw = self.vm.platform().firmware_ram();
        let windows = CodeWindows::new(&ram, fw.as_ref());
        let fw_ptr = ram.extra_code_pointer(fw.as_mut());
        if !windows.contains_fetch(pa) {
            return Err(bad("PC outside RAM window for XMM probe"));
        }
        if self.window != Some(windows.primary)
            || self.fw_window != windows.secondary
            || self.fw_ptr != fw_ptr
        {
            if !self.cache.has_peers() {
                self.cache.write()?.reset(&mut self.stats);
            }
            self.fast.clear_all();
            (self.window, self.fw_window, self.fw_ptr) =
                (Some(windows.primary), windows.secondary, fw_ptr);
        }
        let limit = budget.min(64) as u8;
        let max = ((4096 - pa as usize % 4096) / 4).min(usize::from(limit));
        let mut words = Vec::with_capacity(max);
        ram.fetch_words(fw.as_ref(), pa, max, &mut words)?;
        let _ = (fw, ram);
        if words.is_empty() {
            return Err(bad("empty fetch for XMM probe"));
        }
        let (ctx, timer) = self.exec_ctx(layout, smp_mode, false, false);
        let start = self.collecting_stats().then(std::time::Instant::now);
        let mut compile = |input: &[u32]| {
            compile_until(
                &mut self.scratch,
                BlockInput {
                    pc,
                    words: input,
                    trace: None,
                    page: None,
                    variable: false,
                },
                CompileConfig {
                    layout,
                    chain_shift: layout.shift(pc),
                    policy,
                    simd: self.simd,
                    sys: ctx.mode,
                    physical_page: u64::MAX,
                },
                smp_mode,
            )?;
            Ok::<_, VmmError>(self.scratch.block.code.bytes.len())
        };
        if compile(&words)? > self.capacity {
            compile(&words[..1])?;
        }
        if let Some(start) = start {
            self.stats.compile_ns += start.elapsed().as_nanos() as u64;
        }
        self.scratch.block.head_exclusive = smp_mode && head_exclusive(words[0]);
        let block = &self.scratch.block;
        if block.lowered_insns == 0 || block.code.bytes.is_empty() {
            return Err(bad("XMM probe block has no lowered native instructions"));
        }
        let key = Key {
            pc,
            physical_page: pa & !4095,
            context: ctx,
            epoch: self.cache.read()?.epoch,
            baseline: self.simd == Simd::default(),
            probe: true,
            limit,
        };
        MissCompiler {
            cache: &mut self.cache,
            fast: &mut self.fast,
            stats: &mut self.stats,
            scratch: &mut self.scratch,
            validation_words: &mut self.validation_words,
            capacity: self.capacity,
            simd: self.simd,
            policy,
            trace: None,
        }
        .publish_block(self.vm.platform(), key, pa, &words, None)?;
        self.refresh_pauth_layouts();
        let borrow = self.vm.native_entry();
        let mut ram = borrow
            .platform
            .ram()
            .ok_or_else(|| bad("RAM unavailable for XMM probe"))?;
        let mut fw = borrow.platform.firmware_ram();
        let (final_windows, final_fw_ptr, final_smp) = (
            CodeWindows::new(&ram, fw.as_ref()),
            ram.extra_code_pointer(fw.as_mut()),
            borrow.platform.is_smp(),
        );
        if final_smp != smp_mode
            || self.window != Some(final_windows.primary)
            || self.fw_window != final_windows.secondary
            || self.fw_ptr != final_fw_ptr
            || !final_windows.contains_fetch(pa)
        {
            let _ = (fw, ram);
            self.reset_changed_context();
            (self.window, self.fw_window, self.fw_ptr) = (
                Some(final_windows.primary),
                final_windows.secondary,
                final_fw_ptr,
            );
            return Err(bad(
                "execution context or RAM window changed during XMM probe",
            ));
        }
        let excl_active = Self::sample_up_excl_active(smp_mode, &self.up_active, &self.monitor);
        self.fast
            .bind(borrow.cpu, smp_mode, &mut ram, &mut self.stats);
        let guard = self.cache.read()?;
        if self
            .tlbi_sync
            .as_ref()
            .is_some_and(|(h, _)| h.epoch() != observed_epoch)
        {
            return Err(bad("coherence epoch changed before XMM entry"));
        }
        let (_, Some(entry)) = guard.lookup_budget(key) else {
            return Err(bad("XMM probe block invalidated before entry"));
        };
        if let CacheRef::Shared(cache) = &guard {
            self.cursor.sync(cache, &mut self.fast);
        }
        if smp_mode {
            // The register probe always compiles without a fast-native guard.
            self.fast.sync_guarded_ibtc(ctx);
        } else {
            self.fast.sync_active_ibtc_ctx(ctx);
        }
        let (ret, ok) = trampoline::enter_and_verify_xmm(
            &guard,
            entry,
            &mut self.jit_ctx,
            borrow.cpu,
            TrampolineArgs {
                timer,
                stats: borrow.stats,
                soft: borrow.soft,
                traced: true,
                core_regs: false,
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
        let _ = &fw;
        let ret = if self.collecting_stats() {
            self.account_native::<true>(ret, smp_mode)?
        } else {
            self.account_native::<false>(ret, smp_mode)?
        };
        if ret.retired == 0 {
            return Err(bad("XMM probe retired zero guest instructions"));
        }
        Ok((ret.retired, ok))
    }
}

#[cfg(test)]
mod tests;
