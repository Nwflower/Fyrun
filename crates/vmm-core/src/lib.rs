//! Core OS-agnostic VMM engine.
//!
//! Provides:
//! - [`bus`]: Lock-free snapshot-swapped MMIO and x86 I/O port routing bus.
//! - [`memory`]: Split low/high guest RAM and lease-tracked dynamic GPA region manager.
//! - [`vmstate`]: Deterministic streaming VMState snapshot and quiesce/resume orchestrator.
//! - [`control`]: OS-agnostic JSON-line Control Plane RPC v1 protocol and dispatcher.
//! - [`control_session`]: Per-connection framing, replies and cooperative shutdown.

pub mod bus;
pub mod control;
pub mod control_session;
pub mod memory;
mod memory_backing;
mod memory_lease;
pub mod sha256;
pub mod vmstate;

use serde::{Deserialize, Serialize};
use vmm_contracts::{ContractVersion, MemoryLayout, VmmError};

/// Immutable validated machine memory blueprint used to build lock-free GPA routing tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineBlueprint {
    pub contract: ContractVersion,
    pub layout: MemoryLayout,
    pub vcpu_count: u16,
}

impl MachineBlueprint {
    pub fn new(layout: MemoryLayout, vcpu_count: u16) -> Result<Self, VmmError> {
        if vcpu_count == 0 {
            return Err(VmmError::InvalidConfig("vcpu_count must be >= 1".into()));
        }
        layout.validate()?;
        Ok(Self {
            contract: ContractVersion::CURRENT,
            layout,
            vcpu_count,
        })
    }

    pub fn to_json(&self) -> Result<String, VmmError> {
        serde_json::to_string(self)
            .map_err(|e| VmmError::InvalidConfig(format!("serialize blueprint: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_blueprint_validates_and_serializes() {
        let bp = MachineBlueprint::new(MemoryLayout::macos_q35(), 8).expect("valid blueprint");
        assert_eq!(bp.vcpu_count, 8);
        assert_eq!(bp.contract, ContractVersion::V1_3);
        assert!(bp.to_json().expect("json").contains("V1_3"));
        let unknown = serde_json::from_str::<vmm_contracts::TuningProfile>(
            r#"{"schema":1,"id":"bad","pauth_policy":"NullCompat"}"#,
        );
        assert!(unknown.is_err());
    }
}
