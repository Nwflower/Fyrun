//! Shared JIT coherence/publication helpers and guarded GPR/XMM ABI probe.
use super::abi::IbtcContext;
use super::cache::{CacheMut, CacheRef, CodeCache, EntryPoint, Key};
use super::compile::{BlockInput, CompileConfig, CompileScratch, compile_until};
use super::engine::Tier1JitEngine;
use super::inline_block::Fetch;
use super::lower::sys::make_exec_ctx;
use super::ram::{CodeWindows, JitPlatform, RamExt};
use super::tlb::banks::FastTlbBanks;
use super::trampoline::{self, TrampolineArgs};
use fyrun_arm64::{CpuState, El0Trace, Invalidate, PauthPolicy};
use fyrun_types::VmmError;

pub(super) use super::abi::EncoderFeatures as Simd;

// Only allow ordinary loads and computations with no patched successors.
// Indirect branches use the caller's IBTC (empty in guarded SMP mode).
pub(super) fn store_mode_independent(ir: &super::ir::Ir) -> bool {
    use fyrun_arm64::Instruction::{Branch, IntExt, Integer, Nop};
    ir.nodes.iter().all(|node| {
        matches!(
            node.insn,
            Ok(Integer { .. } | IntExt(_) | Nop | Branch { .. })
        ) || node.access.is_some_and(|a| a.transfer.load)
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

    pub(super) fn profile_slow_exit(&mut self, word: Option<u32>) {
        if !self.profiling {
            return;
        }
        let decoded = word.map(|w| (w, fyrun_arm64::decode(w)));
        let insn = decoded.and_then(|(_, r)| r.ok());
        let (dec, _) = super::lower::sys::decode_slow_insn(
            self.vm.state(),
            self.vm.pauth_policy(),
            word,
            insn,
        );
        if let Some((_, va)) = dec.access {
            self.fast.prepare_profile(self.layout(), va);
        }
        self.record_exit(decoded, dec.access);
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
    ) -> Result<(Key, Option<EntryPoint>), VmmError> {
        let private = matches!(self.cache, CodeCache::Private(_));
        let head = fetch.tail()[0];
        if key.context.mode.lockfree_smp_store
            && head & (1 << 23) == 0
            && matches!(
                fyrun_arm64::decode(head),
                Ok(fyrun_arm64::Instruction::Exclusive(_))
            )
        {
            // Only a change of execution context invalidates dispatch's negative lookup.
            (key.context, *timer) = make_exec_ctx(
                cpu,
                key.context.layout,
                self.policy,
                key.context.smp,
                platform.cntvct_fast_path(),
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
                    (found_key, entry)
                } else {
                    (key, None)
                });
            }
        }
        let slice = self.compile_miss(fetch, key)?;
        let (pa, input) = match fetch.page() {
            Some(page) => (key.physical_page, page),
            None => (key.physical_page | (key.pc & 4095), slice),
        };
        let published = self.publish_block(platform, key, pa, input, protected)?;
        Ok(if private {
            published.map_or((key, None), |(key, entry)| (key, Some(entry)))
        } else {
            (key, None)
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
        self.fast.select(self.vm.state());
        self.fast.sync_active_ibtc_ctx(ctx);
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
        self.fast.sync_active_ibtc_ctx(ctx);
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
mod tests {
    use super::*;
    use crate::SharedCodeCache;
    use fyrun_arm64::{Interpreter, TranslationMode};
    use fyrun_machine_arm64::{Arm64Machine, Arm64MachineConfig, platform::RAM_BASE};
    use fyrun_types::{Gpa, GuestMemory};
    use std::sync::Arc;

    #[test]
    fn smp_reuses_only_store_independent_unlinked_paths() -> Result<(), VmmError> {
        let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20).with_vcpus(2))?;
        let mut cpu = m.initial_cpu_state();
        let pc = cpu.pc;
        cpu.x[1] = RAM_BASE + 0x8000;
        cpu.x[30] = pc;
        // ADD; RET, ADD; B back, STR; RET. Only the first path can be shared.
        let words = [
            0x9100_0400u32,
            0xd65f_03c0,
            0x9100_0400,
            0x17ff_ffff,
            0xf900_0020,
            0xd65f_03c0,
        ];
        m.memory()
            .write_gpa(Gpa(pc), words.map(u32::to_le_bytes).as_flattened())?;
        let mut jit = Tier1JitEngine::new(m.config().exec_config, m.vcpu_platform(0)?, 0)?;
        jit.replace_state(cpu)?;
        for offset in [0, 8, 16] {
            jit.vm.native_entry().cpu.pc = pc + offset;
            assert_eq!(jit.run(2)?.retired, 2);
            let before = jit.stats().compiled_blocks;
            assert!(
                m.monitor()
                    .record_with::<VmmError>(1, RAM_BASE + 0x9000, 8, || Ok(0))?
                    .is_ok()
            );
            jit.vm.native_entry().cpu.pc = pc + offset;
            assert_eq!(jit.run(2)?.retired, 2);
            m.monitor().clear_vcpu(1)?;
            assert_eq!(jit.stats().compiled_blocks - before, u64::from(offset != 0));
        }
        Ok(())
    }

    #[test]
    fn shared_prefix_preserves_flags_loads_and_peer_invalidation() -> Result<(), VmmError> {
        let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20))?;
        let mut cpu = m.initial_cpu_state();
        let pc = cpu.pc;
        cpu.x[1] = RAM_BASE + 0x8000;
        cpu.x[0] = 1;
        // SUBS; ADC; LDR; ADD; LDR; ADDS; CSEL; B back
        let words = [
            0xf100_0400u32,
            0x9a1f_03e2,
            0xf940_0023,
            0x9100_0463,
            0xf940_0424,
            0xb100_0484,
            0x9a84_0065,
            0x17ff_fff9,
        ];
        m.memory()
            .write_gpa(Gpa(pc), words.map(u32::to_le_bytes).as_flattened())?;
        let cfg = m.config().exec_config;
        let shared = Arc::new(SharedCodeCache::new(65536)?);
        let make = || Tier1JitEngine::new_shared(cfg, m.vcpu_platform(0)?, 0, shared.clone());
        let (mut jit, mut peer) = (make()?, make()?);
        let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, m.vcpu_platform(0)?, 0)?;
        jit.replace_state(cpu.clone())?;
        peer.replace_state(cpu.clone())?;
        vm.replace_state(cpu)?;
        for budget in [1, 2, 3, 7, 4, 1, 5, 6, 2] {
            jit.vm.native_entry().cpu.pc = pc;
            vm.native_entry().cpu.pc = pc;
            assert_eq!(jit.run(budget)?, vm.run(budget)?);
            assert_eq!(jit.state(), vm.state());
        }
        assert_eq!(jit.stats().compiled_blocks, 2);
        assert_eq!(peer.run(2)?.retired, 2);
        assert_eq!(peer.stats().compiled_blocks, 0);
        assert!(peer.evict_code_granule(pc, true));
        assert!(peer.evict_code_granule(pc, false));
        assert!(!peer.evict_code_granule(pc, false));
        m.memory()
            .write_gpa(Gpa(pc), &0x9100_1c00u32.to_le_bytes())?;
        jit.vm.native_entry().cpu.pc = pc;
        let old = jit.state().x[0];
        assert_eq!(jit.run(1)?.retired, 1);
        assert_eq!(jit.state().x[0], old.wrapping_add(7));
        assert_eq!(jit.stats().compiled_blocks, 3);
        Ok(())
    }
}
