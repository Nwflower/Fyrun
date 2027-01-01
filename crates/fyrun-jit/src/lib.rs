//! AArch64 to x86-64 dynamic translation and native code cache.
#![deny(unsafe_code)]
#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]

// Shared x64 code with per-vCPU execution state. Native code uses eight saved GPRs and thirteen cached vector registers.
mod abi;
mod cache;
mod compile;
pub mod emit;
pub use emit::{sse as emit_sse, x64 as emit_x64};
mod engine;
mod exit_profile;
mod exits;
mod fast_traps;
mod fp_convert;
pub mod hardware;
mod inline_block;
mod ir;
mod lower;
mod probe;
mod ram;
mod regalloc;
mod self_loop;
mod tlb;
#[allow(unsafe_code)]
mod trampoline;
mod xmm_cache;

pub use cache::SharedCodeCache;
pub use engine::{JitStats, Tier1JitEngine};
pub use fyrun_arm64::CntvctFastPath;
pub use fyrun_arm64::{DispatchBailReason, ExitEdge, ExitProfile, ExitReasonBucket};
pub use ram::{JitPlatform, LeasedRam, Ram};
