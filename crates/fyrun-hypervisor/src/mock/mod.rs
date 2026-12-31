//! Deterministic in-memory hypervisor for tests without WHP/KVM privileges.

mod vcpu;
mod vm;

pub use vm::MockHypervisorVm;
