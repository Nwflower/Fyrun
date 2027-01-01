use crate::DispatchBailReason as Bail;
use crate::{JitPlatform, Ram, SharedCodeCache, Tier1JitEngine};
use fyrun_arm64::atomic::ExclusiveMonitor;
use fyrun_arm64::{Platform, coherence::TlbiBroadcast};
use fyrun_machine_arm64::{Arm64Machine, Arm64MachineConfig, platform::RAM_BASE};
use fyrun_types::{BusAccessResult, Gpa, GuestMemory, VmmError};
use std::{cell::Cell, sync::Arc};

#[test]
fn scratch_survives_mixed_blocks_and_preserves_fresh_encoding() -> Result<(), VmmError> {
    let layout = super::Layout::new(&fyrun_arm64::CpuState::default(), 1024);
    let mut scratch = super::CompileScratch::for_engine();
    let policy = fyrun_arm64::PauthPolicy::NullCompat;
    let buffers = |s: &super::CompileScratch| {
        let code = &s.block.code;
        [
            s.ir.nodes.capacity(),
            code.bytes.capacity(),
            code.exits.capacity(),
            code.cold_sites.capacity(),
            code.pc_leave_sites.capacity(),
            code.ibtc_miss_sites.capacity(),
            code.up_probe_sites.capacity(),
            s.block.edges.capacity(),
            s.block.loop_body.capacity(),
        ]
    };
    let initial = buffers(&scratch);
    let mut pressure = None;
    for words in [
        &[0xf940_03e0, 0xd65f_03c0][..],
        &[0xf940_0024, 0xf100_0442, 0x54ff_ffc1],
        &[0xf940_0262, 0xf940_0663, 0x9100_04a4, 0x9100_04e6],
        &[0xd503_201f],
        &[0xf940_0262, 0xf940_0663, 0x9100_04a4, 0x9100_04e6],
    ] {
        super::compile_until(
            &mut scratch,
            super::BlockInput {
                pc: 0,
                words,
                trace: None,
                page: None,
                variable: false,
            },
            super::CompileConfig {
                layout,
                chain_shift: layout.shift(0),
                policy,
                simd: Default::default(),
                sys: Default::default(),
                physical_page: u64::MAX,
            },
            false,
        )?;
        let fresh = super::compile(0, words, layout, policy, false, Default::default())?;
        assert_eq!(scratch.block.code.bytes, fresh.code.bytes);
        assert_eq!(buffers(&scratch), initial);
        let ir = &scratch.ir;
        if words.len() == 4 {
            assert_eq!(ir.next_use.len(), 4);
            assert_eq!(ir.spans.len(), 1);
            let storage = (ir.next_use.as_ptr(), ir.spans.as_ptr());
            assert_eq!(*pressure.get_or_insert(storage), storage);
        } else {
            assert!(ir.next_use.is_empty() && ir.spans.is_empty());
            if pressure.is_none() {
                assert_eq!((ir.next_use.capacity(), ir.spans.capacity()), (0, 0));
            }
        }
    }
    Ok(())
}

// Interrupt a miss at a chosen RAM borrow, while the entry guard is dropped.
struct Bus<P> {
    inner: P,
    countdown: Cell<u8>,
    event: Bail,
}

impl<P: Platform> Platform for Bus<P> {
    fn read(&mut self, gpa: Gpa, b: &mut [u8]) -> Result<BusAccessResult, VmmError> {
        self.inner.read(gpa, b)
    }
    fn write(&mut self, gpa: Gpa, b: &[u8]) -> Result<BusAccessResult, VmmError> {
        self.inner.write(gpa, b)
    }
    fn is_smp(&self) -> bool {
        self.event != Bail::FetchOrWindow || self.countdown.get() == 0
    }
    fn exclusive_monitor(&self) -> Option<&Arc<ExclusiveMonitor>> {
        self.inner.exclusive_monitor()
    }
    fn tlbi_sync(&self) -> Option<&Arc<TlbiBroadcast>> {
        self.inner.tlbi_sync()
    }
}
impl<P: JitPlatform> JitPlatform for Bus<P> {
    fn ram(&self) -> Option<Ram<'_>> {
        self.countdown.set(self.countdown.get().saturating_sub(1));
        if self.countdown.get() == 0 && self.event != Bail::FetchOrWindow {
            self.countdown.set(u8::MAX);
            match self.event {
                Bail::PublishOrLookupMiss => return None,
                Bail::FastNativeLost => {
                    self.exclusive_monitor()?
                        .record_with::<VmmError>(1, RAM_BASE + 0x2000, 8, || Ok(0))
                        .ok()?
                        .ok()?;
                }
                Bail::TlbiEpochChanged => self.tlbi_sync()?.bump_epoch(),
                _ => unreachable!(),
            }
        }
        self.inner.ram()
    }
}

#[test]
fn publication_retries_only_transient_bails_and_profiles_actual_entries() -> Result<(), VmmError> {
    for reason in [
        Bail::PublishOrLookupMiss,
        Bail::FastNativeLost,
        Bail::TlbiEpochChanged,
    ] {
        let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20).with_vcpus(2))?;
        let cpu = m.initial_cpu_state();
        m.memory()
            .write_gpa(Gpa(cpu.pc), &0x9100_0400u32.to_le_bytes())?;
        let bus = Bus {
            inner: m.vcpu_platform(0)?,
            countdown: Cell::new(2),
            event: reason,
        };
        let cache = Arc::new(SharedCodeCache::new(1 << 20)?);
        let mut jit = Tier1JitEngine::new_shared(m.config().exec_config, bus, 0, cache.clone())?;
        jit.replace_state(cpu)?;
        jit.enable_telemetry();
        jit.set_exit_profiling(true);
        jit.jit_ctx.exit_edge = crate::ExitEdge::DirectSlow as u8;
        let out = jit.run(1)?;
        assert_eq!((out.steps, out.retired), (1, 1));
        let profile = jit.exit_profile();
        let slow = u64::from(reason == Bail::PublishOrLookupMiss);
        assert_eq!(jit.stats().slow_steps, slow, "{reason:?}");
        assert_eq!(jit.stats().native_retired, 1 - slow);
        assert_eq!(profile.total(), slow, "{reason:?}");
        assert_eq!(
            profile.edge_counts[crate::ExitEdge::DispatchBail as usize],
            slow
        );
        assert_eq!(
            profile.dispatch_bail_counts[reason as usize], slow,
            "{reason:?}"
        );
        let guarded = u64::from(reason == Bail::FastNativeLost);
        assert_eq!(profile.guarded_source_counts, [guarded, 0, 0]);
        assert_eq!(jit.stats().smp_guarded_entries, guarded);
    }
    Ok(())
}

#[test]
fn short_budget_publication_and_smp_transition() -> Result<(), VmmError> {
    let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20).with_vcpus(2))?;
    let pc = m.initial_cpu_state().pc;
    let code = [0x9100_0400u32, 0x17ff_ffff].map(u32::to_le_bytes).concat(); // ADD X0, X0, #1; B -4
    m.memory().write_gpa(Gpa(pc), &code)?;
    // Switch into SMP during the second RAM borrow of a miss.
    let bus = Bus {
        inner: m.vcpu_platform(0)?,
        countdown: Cell::new(u8::MAX),
        event: Bail::FetchOrWindow,
    };
    let cache = Arc::new(SharedCodeCache::new(1 << 20)?);
    let mut jit = Tier1JitEngine::new_shared(m.config().exec_config, bus, 0, cache)?;
    jit.replace_state(m.initial_cpu_state())?;
    let slot = super::ibtc_slot(pc);

    assert_eq!(jit.run(1)?.retired, 1);
    assert_eq!(jit.fast.active_ibtc()[slot].target, 0);
    jit.vm.native_entry().cpu.pc = pc;
    assert_eq!(jit.run(2)?.retired, 2);
    assert_eq!(jit.fast.active_ibtc()[slot].pc, pc);
    let compiled = jit.stats().compiled_blocks;
    assert_eq!(compiled, 2);
    assert_eq!(jit.run(64)?.retired, 64);
    assert_eq!(jit.stats().compiled_blocks, compiled);

    assert_eq!(jit.run(1)?.retired, 1); // Reuse the short key when the full block cannot fit.
    jit.set_exit_profiling(true);
    jit.platform().countdown.set(2);
    assert_eq!(jit.run(1)?.retired, 1);
    assert!(jit.platform().is_smp());
    assert_eq!(jit.stats().slow_steps, 1);
    assert_eq!(
        jit.exit_profile().dispatch_bail_counts[Bail::FetchOrWindow as usize],
        1
    );
    assert_eq!(jit.fast.active_ibtc()[slot].target, 0);
    assert_eq!(jit.run(2)?.retired, 2);
    assert_eq!(jit.stats().compiled_blocks, compiled + 2);
    assert_eq!(jit.fast.active_ibtc()[slot].pc, pc);
    Ok(())
}

#[test]
fn scalar_fast_tlb_hot_size() -> Result<(), VmmError> {
    // Includes the 19-byte cold second-way probe per access and 27-byte
    // cold UP probe per store. Neither changes the original hot sizes.
    let stats = cfg!(any(debug_assertions, feature = "jit-stats"));
    let layout = super::Layout::new(&fyrun_arm64::CpuState::default(), 1024);
    for (words, hot, cold) in [
        (&[0xf940_0024][..], 86, 62),
        (&[0xf900_0044], 100, 99),
        (&[0xf940_0024, 0xf900_0044], 153, 154),
    ] {
        let block = super::compile(
            0,
            words,
            layout,
            fyrun_arm64::PauthPolicy::NullCompat,
            false,
            Default::default(),
        )?;
        let cold_len = block.code.bytes.len() - block.hot_len;
        println!("{words:x?} hot={} cold={cold_len}", block.hot_len);
        assert_eq!(block.hot_len, hot - if stats { 0 } else { 10 });
        assert_eq!(
            cold_len,
            cold - if !stats && words.len() == 2 { 5 } else { 0 }
        );
    }
    Ok(())
}
