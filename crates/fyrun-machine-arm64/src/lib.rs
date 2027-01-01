//! ARM64 board assembly, boot services, interrupt controllers and vCPU scheduling.
#![deny(unsafe_code)]

pub mod gic;
pub mod platform;
pub mod smp;

// The machine API exposes only the configuration and outcomes used by clients.
use fyrun_arm64::*;
pub use fyrun_arm64::{
    CpuState, DispatchBailReason, El0Trace, ExecutionStats, ExitEdge, ExitProfile, ExitReason,
    ExitReasonBucket, MAX_TRACE_CAPACITY, PauthPolicy, trace,
};
pub use gic::GicV3;
pub use platform::{Arm64Machine, Arm64MachineConfig};
pub use smp::{Arm64SmpRunner, SmpEngineKind, SmpRunOutcome};

#[cfg(test)]
mod atomic_tests;
