//! Shared x64 code with per-vCPU execution state. Native code uses eight saved GPRs and thirteen cached vector registers.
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

pub use crate::exit_profile::{ExitProfile, ExitReasonBucket};
pub use crate::platform_trait::CntvctFastPath;
pub use cache::SharedCodeCache;
pub use engine::{JitStats, Tier1JitEngine};
pub use ram::{JitPlatform, LeasedRam, Ram};
