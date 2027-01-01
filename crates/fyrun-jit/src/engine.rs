pub(super) use super::abi::IbtcContext;
use super::abi::{JitContext, slow_touches_v};
use super::cache::{Cache, CacheCursor, CacheRef, CodeCache, Key, SharedCodeCache};
use super::probe::{Invalidation, MissCompiler, Simd};
use super::ram::{CodeWindows, JitPlatform, RamExt, Window};
use super::tlb::Layout;
use super::tlb::banks::{FastTlbBanks, fetch_page_attrs};
use super::trampoline::{self, TrampolineArgs};
use fyrun_arm64::{
    Arm64ExecConfig, CpuState, ExitReason, Interpreter, RunOutcome, StepOutcome, TranslationMode,
};
use fyrun_types::VmmError;
use std::cell::OnceCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

pub use fyrun_arm64::stats::JitStats;

struct VSyncGuard<'a, P> {
    engine: &'a mut Tier1JitEngine<P>,
}
impl<P> Drop for VSyncGuard<'_, P> {
    fn drop(&mut self) {
        self.engine.flush_v_from_jit();
    }
}

impl<P> Tier1JitEngine<P> {
    #[inline]
    pub(super) fn flush_v_from_jit(&mut self) {
        if self.v_in_jit {
            self.vm.native_entry().cpu.v = self.jit_ctx.v;
            self.v_in_jit = false;
        }
    }
}

pub struct Tier1JitEngine<P> {
    pub(super) vm: Interpreter<P>,
    pub(super) cache: CodeCache,
    pub(super) cursor: CacheCursor,
    pub(super) capacity: usize,
    pub(super) fast: FastTlbBanks,
    pub(super) jit_ctx: Box<JitContext>,
    pub(super) v_in_jit: bool,
    pub(super) monitor: Arc<fyrun_arm64::atomic::ExclusiveMonitor>,
    pub(super) up_active: OnceCell<Arc<AtomicU32>>,
    pub(super) tlbi_sync: Option<(Arc<fyrun_arm64::coherence::TlbiBroadcast>, Arc<AtomicU64>)>,
    pub(super) irq_flag: Option<Arc<AtomicU32>>,
    pub(super) window: Option<Window>,
    pub(super) fw_window: Option<Window>,
    pub(super) fw_ptr: Option<usize>,
    pub(super) remote_tlbi_epoch: u64,
    pub(super) remote_ic_epoch: u64,
    pub(super) stats: JitStats,
    pub(super) scratch: super::compile::CompileScratch,
    fetch_words: Vec<u32>,
    pub(super) validation_words: Vec<u32>,
    // Compilation can inspect watch PCs while native_entry borrows the interpreter.
    trace: Option<Arc<fyrun_arm64::El0Trace>>,
    qarma: fyrun_arm64::pauth_fast::Qarma5Cache,
    cached_tcr_el1: Option<u64>,
    pub(super) pauth_layouts: [fyrun_arm64::native::PauthLayout; 4],
    pub(super) simd: Simd,
    pub(super) profiling: bool,
    pub(super) profile: Option<Box<super::ExitProfile>>,
}

impl<P: JitPlatform> Tier1JitEngine<P> {
    pub fn new(config: Arm64ExecConfig, platform: P, vcpu: u16) -> Result<Self, VmmError> {
        let size = (config.jit_code_cache_mib as usize) << 20;
        Self::with_arena(config, platform, vcpu, size)
    }
    /// Explicit arena size in bytes, including page-sized eviction tests.
    pub fn with_arena(
        config: Arm64ExecConfig,
        platform: P,
        vcpu: u16,
        size: usize,
    ) -> Result<Self, VmmError> {
        Self::with_cache(
            config,
            platform,
            vcpu,
            CodeCache::Private(Box::new(Cache::new(size)?)),
        )
    }

    /// Share only within one machine session with common RAM, firmware and watchpoints.
    pub fn new_shared(
        config: Arm64ExecConfig,
        platform: P,
        vcpu: u16,
        shared: Arc<SharedCodeCache>,
    ) -> Result<Self, VmmError> {
        Self::with_cache(config, platform, vcpu, CodeCache::Shared(shared))
    }

    fn with_cache(
        config: Arm64ExecConfig,
        platform: P,
        vcpu: u16,
        cache: CodeCache,
    ) -> Result<Self, VmmError> {
        let capacity = cache.read()?.capacity();
        let vm = Interpreter::new_with_pauth(config, TranslationMode::SoftTlb, platform, vcpu)?;
        let monitor = vm.monitor();
        let tlbi_sync = vm
            .platform()
            .tlbi_sync()
            .map(|h| (h.clone(), h.epoch_flag()));
        let remote_ic_epoch = tlbi_sync.as_ref().map_or(0, |(h, _)| h.ic_epoch());
        let count = (config.tlb_entries_per_vcpu as usize / 4).min(1024);
        let simd = Simd::detect(fyrun_types::HostSimdCap::Auto);
        Ok(Self {
            irq_flag: vm.platform().irq_flag(vcpu),
            remote_tlbi_epoch: vm.tlbi_epoch(),
            vm,
            cache,
            cursor: CacheCursor::default(),
            capacity,
            fast: FastTlbBanks::new(count),
            jit_ctx: Box::new(JitContext::empty()),
            v_in_jit: false,
            monitor,
            up_active: OnceCell::new(),
            tlbi_sync,
            window: None,
            fw_window: None,
            fw_ptr: None,
            remote_ic_epoch,
            stats: JitStats::default(),
            scratch: super::compile::CompileScratch::for_engine(),
            fetch_words: Vec::with_capacity(1088),
            validation_words: Vec::new(),
            trace: None,
            qarma: fyrun_arm64::pauth_fast::Qarma5Cache::with_ssse3(simd.ssse3),
            cached_tcr_el1: None,
            pauth_layouts: super::abi::pauth_layouts_for_tcr(0),
            simd,
            profiling: false,
            profile: None,
        })
    }

    /// Retained for API compatibility; CSEL/CSINC/CSINV/CSNEG are enabled by default.
    pub fn enable_conditional_select(&mut self) {}
    /// Apply the platform's negotiated TuningProfile ceiling before running.
    pub fn set_host_simd_cap(&mut self, cap: fyrun_types::HostSimdCap) {
        let simd = Simd::detect(cap);
        if simd != self.simd {
            self.clear_context();
            self.simd = simd;
            self.qarma = fyrun_arm64::pauth_fast::Qarma5Cache::with_ssse3(simd.ssse3);
        }
    }

    pub fn state(&self) -> &CpuState {
        self.vm.state()
    }
    /// Set the per-vCPU trace sink before entering native execution.
    pub fn set_el0_trace(&mut self, trace: Option<Arc<fyrun_arm64::El0Trace>>) {
        self.trace.clone_from(&trace);
        self.vm.set_el0_trace(trace);
    }
    pub fn has_private_cache(&self) -> bool {
        matches!(self.cache, CodeCache::Private(_))
    }
    pub fn enable_telemetry(&mut self) {
        self.scratch.telemetry_enabled = true;
    }
    pub(super) fn collecting_stats(&self) -> bool {
        cfg!(feature = "jit-stats") || self.scratch.telemetry_enabled
    }
    pub fn execution_stats(&self) -> fyrun_arm64::ExecutionStats {
        self.vm.stats()
    }
    pub fn stats(&self) -> JitStats {
        self.stats
    }
    pub fn platform(&self) -> &P {
        self.vm.platform()
    }
    /// The monitor, broadcast hub and IRQ flag must remain stable for the engine lifetime.
    pub fn platform_mut(&mut self) -> &mut P {
        self.clear_context();
        self.vm.platform_mut()
    }
    pub fn replace_state(&mut self, state: CpuState) -> Result<(), VmmError> {
        self.flush_v_from_jit();
        self.vm.replace_state(state)?;
        self.clear_context();
        self.cache.check_health()
    }
    pub fn invalidate_all(&mut self) {
        self.vm.invalidate_all();
        // External RAM mutation requires explicit, quiesced invalidation.
        self.reset_arena();
    }
    pub(super) fn clear_fast(&mut self) {
        self.fast.clear_all();
        self.stats.fast_invalidations += 1;
    }
    pub(super) fn evict_code_granule(&mut self, pa: u64, from_write: bool) -> bool {
        let Ok(mut cache) = self.cache.write() else {
            // The enclosing run reports poison even if this is its last step.
            return true;
        };
        let evicted = cache.evict_granule(pa, from_write, &mut self.stats);
        if evicted {
            cache.invalidate_targets(&mut self.fast);
            self.stats.fast_invalidations += 1;
        }
        evicted
    }
    pub(super) fn reset_arena(&mut self) {
        if let Ok(mut cache) = self.cache.write() {
            cache.reset(&mut self.stats);
        }
        self.clear_fast();
    }
    // Called by the slow-step TLB path after broadcast replay. A local
    // IC IALLU has no broadcast, but still invalidates executable bytes.
    pub(super) fn clear_native(&mut self) {
        if self.vm.local_ic() == fyrun_arm64::LocalIc::All || self.vm.writes_hit(|_| false) {
            self.reset_arena();
        } else {
            self.clear_context();
        }
    }
    pub(super) fn clear_context(&mut self) {
        if !self.cache.has_peers() {
            self.reset_arena();
        } else {
            self.clear_fast();
        }
    }
    pub(super) fn layout(&self) -> Layout {
        Layout::new(self.vm.state(), self.fast.len())
    }
    pub(super) fn refresh_pauth_layouts(&mut self) {
        let tcr = self.vm.state().sys.tcr_el1;
        if self.cached_tcr_el1 != Some(tcr) {
            self.pauth_layouts = super::abi::pauth_layouts_for_tcr(tcr);
            self.cached_tcr_el1 = Some(tcr);
        }
    }

    fn dispatch<const WATCH: bool>(
        &mut self,
        budget: u64,
    ) -> Result<Option<(trampoline::Return, bool)>, VmmError> {
        self.sync_remote_coherence();
        let observed_epoch = self.remote_tlbi_epoch;
        let pc = self.vm.state().pc;
        if pc & 3 != 0 {
            return Ok(None);
        }
        let layout = self.layout();
        let refills = self.vm.stats().tlb_refills;
        let Some(pa) = self.vm.translate_fetch(pc)? else {
            return Ok(None);
        };
        if self
            .tlbi_sync
            .as_ref()
            .is_some_and(|(h, _)| h.epoch() != observed_epoch)
        {
            self.sync_remote_coherence();
            return Ok(None);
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
            return Ok(None);
        };
        let mut fw = borrow.platform.firmware_ram();
        if borrow.platform.is_smp() != smp_mode {
            self.reset_changed_context();
            return Ok(None);
        }
        let windows = CodeWindows::new(&ram, fw.as_ref());
        let fw_ptr = ram.extra_code_pointer(fw.as_mut());
        if !windows.contains_fetch(pa) {
            return Ok(None);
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
        let (key, hit) = guard.lookup_budget(Key {
            pc,
            physical_page: pa & !4095,
            context: ctx,
            epoch: guard.epoch,
            baseline: self.simd == Simd::default(),
            probe: false,
            limit: budget.min(64) as u8,
        });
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
            let fetch = super::inline_block::Fetch::new(
                &ram,
                fw.as_ref(),
                pa,
                !WATCH && key.limit == 64,
                std::mem::take(&mut self.fetch_words),
            )?;
            if fetch.tail().is_empty() {
                self.fetch_words = fetch.words;
                return Ok(None);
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
            let (key, published) = result?;
            let (key, entry) = if let Some(pinned) = pinned {
                let Some(entry) = published else {
                    return Ok(None);
                };
                if borrow.platform.is_smp() != smp_mode {
                    self.reset_changed_context();
                    return Ok(None);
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
                    return Ok(None);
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
                    return Ok(None);
                }
                self.fast
                    .bind(borrow.cpu, smp_mode, &mut r2, &mut self.stats);
                (ram, fw) = (r2, fw2);
                // Publication released the writer. Re-resolve under the execution
                // guard: a peer may already have recycled the entire arena.
                guard = self.cache.read()?;
                let (key, Some(entry)) = guard.lookup_budget(key) else {
                    return Ok(None);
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
                return Ok(None);
            }
            (key, entry)
        };
        if self
            .tlbi_sync
            .as_ref()
            .is_some_and(|(h, _)| h.epoch() != observed_epoch)
        {
            return Ok(None);
        }
        if let CacheRef::Shared(cache) = &guard {
            self.cursor.sync(cache, &mut self.fast);
        }
        let ctx = key.context;
        self.fast.sync_active_ibtc_ctx(ctx);
        let excl_active = Self::sample_up_excl_active(smp_mode, &self.up_active, &self.monitor);
        let target = guard.arena.rx_ptr().wrapping_add(entry.body) as u64;
        let use_empty = smp_mode && !ctx.mode.lockfree_smp_store;
        if !use_empty && key.limit == 64 && !self.fast.active_ibtc_matches(pc, target) {
            let (global, is_block) = fetch_page_attrs(borrow.soft, borrow.cpu, pc, layout);
            self.fast.install_ibtc(ctx, pc, target, global, is_block);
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
        if ret.pan_changed {
            // SoftTLB permissions are PAN-dependent. No interpreter lookup occurs inside RX.
            self.vm.invalidate_all();
        }
        Ok(Some((ret, use_empty)))
    }

    fn slow<const WATCH: bool>(&mut self, word: Option<u32>) -> Result<StepOutcome, VmmError> {
        self.stats.slow_steps += 1;
        self.profile_slow_exit(word);
        let prev_mmu = super::tlb::banks::MmuSnapshot::capture(&self.vm);
        let (policy, jit_ctx, v_in_jit) =
            (self.vm.pauth_policy(), &self.jit_ctx, &mut self.v_in_jit);
        let mut exec: Option<(super::lower::sys::SlowDecode, bool, u64)> = None;
        let out = self
            .vm
            .step_inner_with::<WATCH>(|cpu, fetched_word, fetched_insn| {
                if *v_in_jit && slow_touches_v(fetched_insn) {
                    cpu.v = jit_ctx.v;
                    *v_in_jit = false;
                }
                let (dec, miss) = super::lower::sys::decode_slow_insn(
                    cpu,
                    policy,
                    Some(fetched_word),
                    fetched_insn,
                );
                exec = Some((dec, miss, cpu.x[0]));
            })
            .inspect_err(|_| self.clear_context())?;
        let (dec, miss, prev_x0) =
            exec.unwrap_or((Default::default(), false, self.vm.state().x[0]));
        if miss {
            self.stats.fast_misses += 1;
        }
        self.finish_slow_step(
            dec.insn,
            dec.access,
            dec.atomic,
            dec.tlbi_op,
            prev_mmu,
            prev_x0,
            out,
        );
        self.cache.check_health()?;
        Ok(out)
    }
    fn irq_unmasked_pending(&self) -> bool {
        let mask = super::abi::irq_mask(self.vm.state().pstate.daif);
        mask != 0
            && self
                .irq_flag
                .as_ref()
                .is_some_and(|f| f.load(Ordering::Acquire) & mask != 0)
    }
    pub(super) fn account_native<const MEASURE: bool>(
        &mut self,
        ret: trampoline::Return,
        guarded: bool,
    ) -> Result<trampoline::Return, VmmError> {
        self.stats.native_retired += ret.retired;
        if MEASURE {
            self.stats.native_entries += 1;
            self.stats.smp_guarded_entries += u64::from(guarded);
        }
        if cfg!(debug_assertions) || MEASURE {
            self.stats.fast_hits += std::mem::take(&mut self.jit_ctx.hits);
            self.stats.chained_transitions +=
                std::mem::take(&mut self.jit_ctx.blocks).saturating_sub(1);
        }
        let stats = self.vm.native_entry().stats;
        stats.retired = stats.retired.wrapping_add(ret.retired);
        if let Some(error) = ret.error {
            self.clear_context();
            return Err(error);
        }
        Ok(ret)
    }
    pub fn run(&mut self, budget: u64) -> Result<RunOutcome, VmmError> {
        self.cache.check_health()?;
        if self.collecting_stats() {
            let start = trampoline::host_ticks();
            let result = self.run_mode::<true>(budget);
            self.stats.host_cycles += trampoline::host_ticks().saturating_sub(start);
            result
        } else {
            self.run_mode::<false>(budget)
        }
    }
    fn run_mode<const MEASURE: bool>(&mut self, budget: u64) -> Result<RunOutcome, VmmError> {
        if self.vm.has_watch_pcs() {
            self.run_loop::<true, MEASURE>(budget)
        } else {
            self.run_loop::<false, MEASURE>(budget)
        }
    }
    fn run_loop<const WATCH: bool, const MEASURE: bool>(
        &mut self,
        budget: u64,
    ) -> Result<RunOutcome, VmmError> {
        let g = VSyncGuard { engine: self };
        let start = g.engine.vm.stats().retired;
        let (mut remaining, mut reason) = (budget, ExitReason::Budget);
        while remaining != 0 {
            g.engine.sync_remote_coherence();
            if g.engine.vm.take_irq()? {
                g.engine.fast.select(g.engine.vm.state());
                remaining -= 1;
                continue;
            }
            let word = if let Some((res, guarded)) = g.engine.dispatch::<WATCH>(remaining)? {
                remaining -= res.steps;
                let res = g.engine.account_native::<MEASURE>(res, guarded)?;
                let epoch0 = g.engine.remote_tlbi_epoch;
                let remote = g.engine.sync_remote_coherence() != Invalidation::None;
                let bumped = g.engine.remote_tlbi_epoch != epoch0;
                if remaining == 0 {
                    break;
                }
                if remote {
                    if res.steps == 0 { None } else { continue }
                } else if res.steps == 0 && res.slow.is_none() {
                    let irq_hint = g.engine.irq_unmasked_pending();
                    if g.engine.vm.take_irq()? {
                        g.engine.fast.select(g.engine.vm.state());
                        remaining -= 1;
                        continue;
                    }
                    if !irq_hint && !bumped {
                        let e2 = g.engine.remote_tlbi_epoch;
                        if g.engine.sync_remote_coherence() == Invalidation::None
                            && g.engine.remote_tlbi_epoch == e2
                        {
                            g.engine.clear_context();
                        }
                    }
                    None
                } else if res.slow.is_none() {
                    continue;
                } else {
                    res.slow
                }
            } else {
                None
            };
            remaining -= 1;
            if let StepOutcome::Exit(exit) = g.engine.slow::<WATCH>(word)? {
                reason = exit;
                break;
            }
        }
        g.engine.cache.check_health()?;
        Ok(RunOutcome {
            reason,
            steps: budget - remaining,
            retired: g.engine.vm.stats().retired.wrapping_sub(start),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fyrun_machine_arm64::{Arm64Machine, Arm64MachineConfig, platform::RAM_BASE};
    use fyrun_types::{Gpa, GuestMemory};

    #[test]
    fn arena_churn_short_budgets() -> Result<(), VmmError> {
        let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20))?;
        let mut cpu = m.initial_cpu_state();
        let pc = cpu.pc;
        cpu.x[0] = 0;
        let words = [0x9100_0400u32; 64];
        m.memory()
            .write_gpa(Gpa(pc), words.map(u32::to_le_bytes).as_flattened())?;
        let mut jit = Tier1JitEngine::new(m.config().exec_config, m.vcpu_platform(0)?, 0)?;
        jit.enable_telemetry();
        jit.replace_state(cpu)?;
        for budget in 1..=30 {
            jit.vm.native_entry().cpu.pc = pc;
            assert_eq!(jit.run(budget)?.retired, budget);
            assert_eq!(jit.state().pc, pc + budget * 4);
            assert_eq!(jit.state().x[0], budget * (budget + 1) / 2);
        }
        let s = jit.stats();
        assert_eq!((s.compiled_blocks, s.arena_resets, s.slow_steps), (2, 0, 0));
        assert_eq!(s.native_retired, 465);
        assert!(jit.cache.read()?.fits(jit.capacity));
        println!(
            "budgets 1..30 compiled={} emitted={} slow={}",
            s.compiled_blocks, s.emitted_code_bytes, s.slow_steps
        );
        jit.vm.native_entry().cpu.pc = pc;
        assert_eq!(jit.run(64)?.retired, 64);
        for budget in [63, 1, 30, 64] {
            jit.vm.native_entry().cpu.pc = pc;
            assert_eq!(jit.run(budget)?.retired, budget);
            assert_eq!(jit.state().pc, pc + budget * 4);
        }
        assert_eq!(
            (jit.stats().compiled_blocks, jit.stats().slow_steps),
            (3, 0)
        );
        Ok(())
    }
}
