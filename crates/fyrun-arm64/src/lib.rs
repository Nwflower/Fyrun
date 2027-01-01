//! Deterministic, single-vCPU AArch64 EL0/EL1 reference execution.
#![deny(unsafe_code)]

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
pub mod native;

mod exit_profile;
pub use exit_profile::{DispatchBailReason, ExitEdge, ExitProfile, ExitReasonBucket};

pub mod arch;
pub mod atomic;
pub mod coherence;
pub mod stats;
pub use coherence::TlbiBroadcast;
mod atomic_ops;
mod decode;
mod exec;
mod interp;
pub mod leased_ram;
mod mmu;
mod neon;
mod pauth;
#[doc(hidden)]
pub mod pauth_fast;
mod platform_trait;
mod softtlb;
mod state;
pub mod trace;
pub use trace::{El0Trace, El0TraceEvent, El0TraceSummary, MAX_TRACE_CAPACITY};

pub use decode::*;
pub use fyrun_types::{
    Arm64ExecConfig, Arm64ExecRoute, GicV3InterruptSink, GicV3IrqKind, PauthPolicy, TcrGranule,
    VmapplePlatformConfig,
};
pub use interp::*;
pub use platform_trait::{CntvctFastPath, CounterSource};
pub use state::*;

/// Returns the default working execution configuration for Apple Silicon macOS guests.
pub const fn default_macos_config() -> Arm64ExecConfig {
    Arm64ExecConfig::macos_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_route_is_route_b_with_16k_hint() {
        let cfg = default_macos_config();
        assert_eq!(cfg.route, Arm64ExecRoute::RouteBHostModeTieredJit);
        assert_eq!(cfg.softtlb_granule_hint, TcrGranule::Granule16K);
        assert_ne!(PauthPolicy::FullQarma5, PauthPolicy::NullCompat);
        assert!(cfg.validate().is_ok());
    }
}
