//! Per-vCPU execution counters shared by the JIT and telemetry consumers.
//! Kept available on interpreter-only targets so reports keep the same schema.
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

// Keep the shutdown, live and aggregate counter sets in sync.
macro_rules! jit_counters {
    ($($(#[$doc:meta])* $field:ident,)+) => {
        #[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
        pub struct JitStats { $($(#[$doc])* pub $field:u64,)+ }

        #[derive(Default)]
        pub struct AtomicJitStats { $($field:AtomicU64,)+ }

        impl AtomicJitStats {
            pub fn publish(&self, stats:JitStats) {
                $(self.$field.store(stats.$field,Relaxed);)+
            }
            pub fn read(&self)->JitStats {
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
