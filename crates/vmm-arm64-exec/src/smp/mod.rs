//! Multi-vCPU ARM64 SMP runner, cross-vCPU `TLBI *IS` broadcast, and WFI/SGI wake hub.
mod idle;
mod pause;
pub(crate) use pause::PauseGate;
mod runner;
mod startup;
mod telemetry;
#[cfg(test)]
mod tests;
mod tlbi;
mod vcpu_exec;

pub use runner::Arm64SmpRunner;
pub use telemetry::{JitStats, LiveTelemetry, VcpuSample};
pub use tlbi::{CoherenceEvent, TlbiBroadcast, TlbiEvents, VcpuWake};
pub use vcpu_exec::{SmpEngineKind, SmpRunOutcome, VcpuExit};
