//! Deterministic, single-vCPU AArch64 EL0/EL1 reference execution.
#![deny(unsafe_code)]

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
pub mod jit;

mod exit_profile;
pub use exit_profile::{ExitProfile, ExitReasonBucket};

pub mod atomic;
mod atomic_ops;
mod decode;
mod exec;
pub mod gic;
mod interp;
mod mmu;
mod neon;
mod pauth;
#[doc(hidden)]
pub mod pauth_fast;
pub mod platform;
mod platform_trait;
pub mod smp;
mod softtlb;
mod state;
pub mod trace;
pub use trace::{El0Trace, El0TraceEvent, El0TraceSummary, MAX_TRACE_CAPACITY};

pub use decode::*;
pub use gic::GicV3;
pub use interp::*;
pub use platform::{Arm64Machine, Arm64MachineConfig};
pub use smp::{Arm64SmpRunner, SmpEngineKind, SmpRunOutcome, TlbiBroadcast};
pub use state::*;
pub use vmm_contracts::{
    Arm64ExecConfig, Arm64ExecRoute, GicV3InterruptSink, GicV3IrqKind, PauthPolicy, TcrGranule,
    VmapplePlatformConfig,
};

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
