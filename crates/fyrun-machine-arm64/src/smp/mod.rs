//! Multi-vCPU ARM64 SMP runner, cross-vCPU `TLBI *IS` broadcast, and WFI/SGI wake hub.
mod idle;
mod pause;
pub(crate) use pause::PauseGate;
pub use pause::{ExternalRunHandle, ExternalRunSession};
mod runner;
mod startup;
mod telemetry;
#[cfg(test)]
mod tests;
mod vcpu_exec;
mod wake;
#[cfg(all(windows, target_arch = "x86_64"))]
mod whp;

pub use crate::coherence::{CoherenceEvent, TlbiBroadcast, TlbiEvents};
pub use crate::stats::JitStats;
pub use runner::{Arm64SmpRunner, DEFAULT_SLICE_BUDGET};
pub use telemetry::{LiveTelemetry, VcpuSample};
pub use vcpu_exec::{SmpEngineKind, SmpRunOutcome, VcpuExit, WhpStats};
pub use wake::VcpuWake;
