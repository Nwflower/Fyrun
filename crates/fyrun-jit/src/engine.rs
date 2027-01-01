mod dispatch;

pub(super) use super::abi::IbtcContext;
use super::abi::{JitContext, slow_touches_v};
use super::cache::{Cache, CacheCursor, CodeCache, SharedCodeCache};
use super::lower::mem::StoreGuard;
use super::probe::{Invalidation, Simd};
use super::ram::{JitPlatform, Window};
use super::tlb::Layout;
use super::tlb::banks::FastTlbBanks;
use super::trampoline;
use crate::DispatchBailReason as Bail;
use dispatch::Dispatch;
use fyrun_arm64::{
    Arm64ExecConfig, CpuState, ExitReason, Interpreter, RunOutcome, StepOutcome, TranslationMode,
};
use fyrun_types::VmmError;
use std::cell::OnceCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

pub use fyrun_arm64::stats::JitStats;

// Bound consecutive no-progress retries even when peers continuously wake us.
const MAX_REDISPATCH_RETRIES: u8 = 4;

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
    pub(super) isr_flag: Option<Arc<AtomicU32>>,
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
    #[cfg(test)]
    before_native: Option<Box<dyn FnMut() + Send>>,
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
        let mut jit_ctx = Box::new(JitContext::empty());
        jit_ctx.pac_hvc = vm.platform().pac_hvc_fast();
        let tlbi_sync = vm
            .platform()
            .tlbi_sync()
            .map(|h| (h.clone(), h.epoch_flag()));
        let remote_ic_epoch = tlbi_sync.as_ref().map_or(0, |(h, _)| h.ic_epoch());
        let count = (config.tlb_entries_per_vcpu as usize / 4).clamp(crate::tlb::FAST_WAYS, 1024);
        let simd = Simd::detect(fyrun_types::HostSimdCap::Auto);
        Ok(Self {
            irq_flag: vm.platform().irq_flag(vcpu),
            isr_flag: vm.platform().isr_flag(vcpu),
            remote_tlbi_epoch: vm.tlbi_epoch(),
            vm,
            cache,
            cursor: CacheCursor::default(),
            capacity,
            fast: FastTlbBanks::new(count),
            jit_ctx,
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
            #[cfg(test)]
            before_native: None,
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
    /// The monitor, PAC handler, broadcast hub and IRQ flag must remain stable for the engine lifetime.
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

    fn slow<const WATCH: bool>(
        &mut self,
        word: Option<u32>,
        bail: Bail,
        lockfree: bool,
    ) -> Result<StepOutcome, VmmError> {
        self.stats.slow_steps += 1;
        self.profile_slow_exit(word, bail, lockfree);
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
    fn zero_step_reason(&mut self, irq_hint: bool, bumped: bool) -> Bail {
        if irq_hint {
            return Bail::IrqPending;
        }
        if bumped {
            return Bail::PureWakeup;
        }
        let epoch = self.remote_tlbi_epoch;
        if self.sync_remote_coherence() != Invalidation::None {
            Bail::RemoteEventsReplayed
        } else if self.remote_tlbi_epoch != epoch {
            Bail::PureWakeup
        } else {
            self.clear_context();
            Bail::ZeroStepOther
        }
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
        let mut retry_streak: u8 = 0;
        while remaining != 0 {
            g.engine.sync_remote_coherence();
            if g.engine.vm.take_irq()? {
                g.engine.fast.select(g.engine.vm.state());
                retry_streak = 0;
                remaining -= 1;
                continue;
            }
            let (word, bail, lockfree) = match g.engine.dispatch::<WATCH>(remaining)? {
                Dispatch::Bail(Bail::TlbiEpochChanged | Bail::FastNativeLost)
                    if retry_streak < MAX_REDISPATCH_RETRIES =>
                {
                    retry_streak += 1;
                    continue;
                }
                Dispatch::Bail(reason) => (None, reason, false),
                Dispatch::Native(res, mode) => {
                    remaining -= res.steps;
                    if res.steps != 0 {
                        retry_streak = 0;
                    }
                    let res = g
                        .engine
                        .account_native::<MEASURE>(res, mode == StoreGuard::Smp)?;
                    let epoch0 = g.engine.remote_tlbi_epoch;
                    let remote = g.engine.sync_remote_coherence() != Invalidation::None;
                    let bumped = g.engine.remote_tlbi_epoch != epoch0;
                    if remaining == 0 {
                        break;
                    }
                    if remote && res.steps != 0 {
                        continue;
                    }
                    if res.slow.is_some() {
                        // After replay the old instruction may no longer be current.
                        if remote {
                            (None, Bail::RemoteEventsReplayed, false)
                        } else {
                            (res.slow, Bail::None, mode == StoreGuard::None)
                        }
                    } else if res.steps == 0 {
                        let irq_hint = g.engine.irq_unmasked_pending();
                        if g.engine.vm.take_irq()? {
                            g.engine.fast.select(g.engine.vm.state());
                            retry_streak = 0;
                            remaining -= 1;
                            continue;
                        }
                        let reason = if remote {
                            Bail::RemoteEventsReplayed
                        } else {
                            g.engine.zero_step_reason(irq_hint, bumped)
                        };
                        if (remote || reason == Bail::PureWakeup)
                            && retry_streak < MAX_REDISPATCH_RETRIES
                        {
                            retry_streak += 1;
                            continue;
                        }
                        (None, reason, false)
                    } else {
                        continue;
                    }
                }
            };
            retry_streak = 0;
            remaining -= 1;
            if let StepOutcome::Exit(exit) = g.engine.slow::<WATCH>(word, bail, lockfree)? {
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
    fn guarded_first_compile_skips_fetch_only_for_exclusive_heads() -> Result<(), VmmError> {
        for shared in [false, true] {
            let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20).with_vcpus(2))?;
            let mut cpu = m.initial_cpu_state();
            let pc = cpu.pc;
            cpu.x[1] = RAM_BASE + 0x8000;
            cpu.x[30] = pc;
            // LDXR, STXR, STR and STLR, each followed by RET. STLR also
            // decodes as Exclusive but has bit 23 set.
            let ret = 0xd65f_03c0;
            let words = [
                0xc85f_7c22u32,
                ret,
                0xc803_7c22,
                ret,
                0xf900_0022,
                ret,
                0xc89f_fc22,
                ret,
            ];
            m.memory()
                .write_gpa(Gpa(pc), words.map(u32::to_le_bytes).as_flattened())?;
            let cfg = m.config().exec_config;
            let platform = m.vcpu_platform(0)?;
            let mut jit = if shared {
                Tier1JitEngine::new_shared(
                    cfg,
                    platform,
                    0,
                    Arc::new(SharedCodeCache::new(1 << 20)?),
                )?
            } else {
                Tier1JitEngine::with_arena(cfg, platform, 0, 1 << 20)?
            };
            jit.replace_state(cpu)?;
            jit.enable_telemetry();
            jit.set_exit_profiling(true);
            for (offset, exclusive) in [(0, true), (8, true), (16, false), (24, false)] {
                m.monitor()
                    .record_with::<VmmError>(1, RAM_BASE + 0x9000, 8, || Ok(0))??;
                jit.vm.native_entry().cpu.pc = pc + offset;
                assert_eq!(jit.run(2)?.retired, 2);
                m.monitor().clear_vcpu(0)?;
                m.monitor().clear_vcpu(1)?;
                let before = jit.stats();
                jit.reset_exit_profile();
                // Fetch::new always fills this buffer before resolve_miss.
                jit.fetch_words.clear();
                jit.vm.native_entry().cpu.pc = pc + offset;
                assert_eq!(jit.run(2)?.retired, 2);
                let after = jit.stats();
                if exclusive {
                    assert!(jit.fetch_words.is_empty());
                    assert_eq!(after.compiled_blocks, before.compiled_blocks);
                    assert_eq!(after.slow_steps, before.slow_steps);
                    assert_eq!(after.smp_guarded_entries, before.smp_guarded_entries + 1);
                    assert_eq!(jit.exit_profile().guarded_source_counts, [0, 1, 1]);
                } else {
                    assert!(!jit.fetch_words.is_empty());
                    assert_eq!(after.compiled_blocks, before.compiled_blocks + 1);
                    assert_eq!(after.smp_guarded_entries, before.smp_guarded_entries);
                    assert_eq!(jit.exit_profile().guarded_source_counts, [0; 3]);
                }
                m.monitor().clear_vcpu(0)?;
            }
        }
        Ok(())
    }

    #[test]
    fn native_epoch_poll_retries_until_progress_or_cap() -> Result<(), VmmError> {
        for reason in [Bail::PureWakeup, Bail::RemoteEventsReplayed] {
            for mut bumps in [MAX_REDISPATCH_RETRIES, u8::MAX] {
                let m =
                    Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20).with_vcpus(2))?;
                let mut cpu = m.initial_cpu_state();
                cpu.x[0] = 0;
                let words = [0x9100_0400u32; 2];
                m.memory()
                    .write_gpa(Gpa(cpu.pc), words.map(u32::to_le_bytes).as_flattened())?;
                let mut jit = Tier1JitEngine::new(m.config().exec_config, m.vcpu_platform(0)?, 0)?;
                jit.replace_state(cpu)?;
                jit.enable_telemetry();
                jit.set_exit_profiling(true);
                // A second forced step must get a fresh retry allowance.
                let slow = if bumps > MAX_REDISPATCH_RETRIES { 2 } else { 0 };
                let budget = slow.max(1);
                let hub = m.tlbi_broadcast_hub().clone();
                // Race the generated entry poll, after dispatch's final epoch check.
                jit.before_native = Some(Box::new(move || {
                    if bumps != 0 {
                        bumps -= 1;
                        if reason == Bail::PureWakeup {
                            hub.bump_epoch();
                        } else {
                            hub.broadcast_tlbi(fyrun_arm64::Invalidate::All, 0);
                        }
                    }
                }));
                let out = jit.run(budget)?;
                assert_eq!([out.steps, out.retired, jit.state().x[0]], [budget; 3]);
                assert_eq!(
                    jit.stats().native_entries,
                    (u64::from(MAX_REDISPATCH_RETRIES) + 1) * budget
                );
                assert_eq!(jit.stats().native_retired, budget - slow);
                assert_eq!(jit.stats().slow_steps, slow);
                assert_eq!(
                    jit.exit_profile().dispatch_bail_counts[reason as usize],
                    slow
                );
            }
        }
        Ok(())
    }

    #[test]
    fn zero_step_separates_wakeup_irq_replay_and_unexplained_return() -> Result<(), VmmError> {
        let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20).with_vcpus(2))?;
        let mut jit = Tier1JitEngine::new(m.config().exec_config, m.vcpu_platform(0)?, 0)?;
        assert_eq!(jit.zero_step_reason(true, true), Bail::IrqPending);
        assert_eq!(jit.zero_step_reason(false, true), Bail::PureWakeup);
        m.tlbi_broadcast_hub().bump_epoch();
        assert_eq!(jit.zero_step_reason(false, false), Bail::PureWakeup);
        m.tlbi_broadcast_hub()
            .broadcast_tlbi(fyrun_arm64::Invalidate::All, 0);
        assert_eq!(
            jit.zero_step_reason(false, false),
            Bail::RemoteEventsReplayed
        );
        assert_eq!(jit.zero_step_reason(false, false), Bail::ZeroStepOther);
        Ok(())
    }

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
