//! Deterministic streaming VMState snapshot engine (OS-agnostic).
//!
//! Orchestrates `check_save_ready -> quiesce -> save_to/load_from -> resume` across registered
//! [`VmStateCodec`](vmm_contracts::VmStateCodec) instances. Restore validates the entire snapshot envelope (header, section
//! headers, device coverage, byte bounds, and `RVMMSEND` footer) BEFORE quiescing or mutating
//! any live device; if a codec fails mid-load, devices are intentionally left quiesced so
//! partially restored state is never resumed against live RAM/vCPUs.

#![deny(unsafe_code)]

mod envelope;
mod manager;
mod stream;
mod transaction;

pub use envelope::{VMSTATE_FOOTER_MAGIC, inspect_header};
pub use manager::VmStateManager;
