//! One writer per cache-line-aligned vCPU. Relaxed samples can straddle a
//! slice boundary. Shutdown totals come directly from joined workers.
use super::vcpu_exec::{SmpRunOutcome, VcpuExit};
use crate::ExecutionStats;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Instant;

// Keep the shutdown, live and aggregate counter sets in sync.
macro_rules! jit_counters {
    ($($(#[$doc:meta])* $field:ident,)+) => {
        #[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
        pub struct JitStats { $($(#[$doc])* pub $field:u64,)+ }

        #[derive(Default)]
        struct AtomicJitStats { $($field:AtomicU64,)+ }

        impl AtomicJitStats {
            fn publish(&self, stats:JitStats) {
                $(self.$field.store(stats.$field,Relaxed);)+
            }
            fn read(&self)->JitStats {
                JitStats { $($field:self.$field.load(Relaxed),)+ }
            }
        }

        impl std::ops::AddAssign for JitStats {
            fn add_assign(&mut self, rhs:Self) {
                $(self.$field=self.$field.wrapping_add(rhs.$field);)+
            }
        }
    };
}

jit_counters! {
    compiled_blocks,
    /// Counted in debug builds, with `jit-stats` or with runtime telemetry.
    chained_transitions,
    native_retired,
    /// Counted in debug builds, with `jit-stats` or with runtime telemetry.
    fast_hits,
    fast_misses,
    fast_invalidations,
    /// Full discards of populated native arenas, including capacity resets.
    cache_flushes,
    arena_resets,
    slow_steps,
    native_entries,
    smp_guarded_entries,
    compile_ns,
    emitted_hot_bytes,
    emitted_cold_bytes,
    emitted_code_bytes,
    /// Sum of host TSC ticks in JIT runs, including compilation and preemption.
    host_cycles,
}

impl SmpRunOutcome {
    pub(super) fn from_workers(vcpus: Vec<VcpuExit>) -> Self {
        let mut exec_stats = ExecutionStats::default();
        let mut jit_stats = JitStats::default();
        let mut exit_profile = None;
        let mut total_wfi_ns = 0;
        for exit in &vcpus {
            let e = exit.exec_stats;
            exec_stats.retired = exec_stats.retired.wrapping_add(e.retired);
            exec_stats.exceptions += e.exceptions;
            exec_stats.tlb_hits += e.tlb_hits;
            exec_stats.tlb_refills += e.tlb_refills;
            exec_stats.tlb_invalidations += e.tlb_invalidations;
            exec_stats.data_hits += e.data_hits;
            exec_stats.data_refills += e.data_refills;
            exec_stats.walks += e.walks;
            jit_stats += exit.jit_stats;
            total_wfi_ns += exit.wfi_ns;
            if let Some(profile) = &exit.exit_profile {
                exit_profile
                    .get_or_insert_with(crate::ExitProfile::default)
                    .merge(profile);
            }
        }
        Self {
            vcpus,
            exec_stats,
            jit_stats,
            exit_profile,
            total_wfi_ns,
        }
    }
}

#[derive(Default, Debug, Clone, Copy)]
pub struct VcpuSample {
    pub retired: u64,
    pub jit: JitStats,
    pub wfi_ns: u64,
    pub el0_slices: u64,
    pub el1_slices: u64,
}

#[derive(Default)]
#[repr(align(64))]
struct Counters {
    retired: AtomicU64,
    jit: AtomicJitStats,
    wfi_ns: AtomicU64,
    el0_slices: AtomicU64,
    el1_slices: AtomicU64,
}

pub struct LiveTelemetry {
    start: Instant,
    slots: Vec<Counters>,
}

// While parked the low bits hold elapsed time outside WFI. A single
// atomic lets the reader include an ongoing wait without double counting.
const PARKED: u64 = 1 << 63;

impl LiveTelemetry {
    pub fn new(vcpus: u16) -> Self {
        Self {
            start: Instant::now(),
            slots: (0..vcpus).map(|_| Counters::default()).collect(),
        }
    }
    pub(super) fn len(&self) -> usize {
        self.slots.len()
    }

    pub(super) fn publish(&self, vcpu: u16, retired: u64, jit: JitStats, el: u8) {
        let slot = &self.slots[usize::from(vcpu)];
        slot.retired.store(retired, Relaxed);
        slot.jit.publish(jit);
        let counter = if el == 0 {
            &slot.el0_slices
        } else {
            &slot.el1_slices
        };
        counter.store(counter.load(Relaxed) + 1, Relaxed);
    }

    fn now(&self) -> u64 {
        self.start.elapsed().as_nanos() as u64
    }

    pub(super) fn wait<T>(&self, vcpu: u16, wfi_ns: &mut u64, wait: impl FnOnce() -> T) -> T {
        let counter = &self.slots[usize::from(vcpu)].wfi_ns;
        let start = self.now();
        let busy = start.saturating_sub(counter.load(Relaxed));
        counter.store(PARKED | busy, Relaxed);
        let result = wait();
        let end = self.now();
        *wfi_ns += end.saturating_sub(start);
        counter.store(end.saturating_sub(busy), Relaxed);
        result
    }

    pub fn snapshot(&self) -> Vec<VcpuSample> {
        self.slots
            .iter()
            .map(|slot| {
                let wfi = slot.wfi_ns.load(Relaxed);
                VcpuSample {
                    retired: slot.retired.load(Relaxed),
                    jit: slot.jit.read(),
                    wfi_ns: if wfi & PARKED != 0 {
                        self.now().saturating_sub(wfi & !PARKED)
                    } else {
                        wfi
                    },
                    el0_slices: slot.el0_slices.load(Relaxed),
                    el1_slices: slot.el1_slices.load(Relaxed),
                }
            })
            .collect()
    }
}
