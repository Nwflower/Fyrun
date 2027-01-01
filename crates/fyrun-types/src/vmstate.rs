//! Deterministic streaming VMState snapshot and quiesce/resume contracts.

use std::io::{Read, Write};

use serde::{Deserialize, Serialize};

use crate::{ContractVersion, DiskLayerBinding, GuestArch, PauthPolicy, VmmError};

/// Fixed 8-byte file header magic for FyRun VMState snapshots.
pub const VMSTATE_MAGIC: [u8; 8] = *b"RVMMSTAT";
/// Frozen VMState envelope schema version.
pub const VMSTATE_SCHEMA_V1: u32 = 1;

/// Ordered file-layer bindings for one writable disk bound to a snapshot.
///
/// Threat model: protects against accidental misuse and software bugs, not
/// deliberate timestamp spoofing by a host attacker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskBinding {
    pub slot: String,
    pub capacity_bytes: u64,
    pub sector_size: u32,
    /// Top layer first, followed by the full backing chain in order.
    pub layers: Vec<DiskLayerBinding>,
}

/// Top-level VMState envelope metadata verified before restoring any device or RAM pages.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmStateHeader {
    pub magic: [u8; 8],
    pub schema_version: u32,
    pub contract_version: ContractVersion,
    pub guest_arch: GuestArch,
    pub vcpu_count: u16,
    pub ram_bytes: u64,
    /// Mandatory for `GuestArch::Arm64` so resumed snapshots never mismatch PAuth semantics.
    pub arm64_pauth_policy: Option<PauthPolicy>,
    /// Writable disk bindings recorded at save time (absent in legacy snapshots).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_bindings: Option<Vec<DiskBinding>>,
}

impl VmStateHeader {
    pub fn validate(&self) -> Result<(), VmmError> {
        if self.magic != VMSTATE_MAGIC {
            return Err(VmmError::VmState("invalid VMState magic".into()));
        }
        if self.schema_version != VMSTATE_SCHEMA_V1 {
            return Err(VmmError::VmState(format!(
                "unsupported VMState schema version {}",
                self.schema_version
            )));
        }
        if self.vcpu_count == 0 || self.ram_bytes == 0 {
            return Err(VmmError::VmState(
                "VMState header requires non-zero vcpu_count and ram_bytes".into(),
            ));
        }
        match (self.guest_arch, self.arm64_pauth_policy) {
            (GuestArch::Arm64, None) => Err(VmmError::VmState(
                "ARM64 VMState header must declare arm64_pauth_policy".into(),
            )),
            (GuestArch::X86_64, Some(_)) => Err(VmmError::VmState(
                "x86-64 VMState header must not carry arm64_pauth_policy".into(),
            )),
            _ => Ok(()),
        }
    }
}

/// Self-describing serialized section metadata for one device instance (e.g. `virtio-sound-0`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmStateSection {
    pub device_kind: String,
    pub instance_id: String,
    pub state_version: u32,
    pub payload_len: u64,
}

/// Deterministic `check -> quiesce -> save_to/load_from -> resume` lifecycle contract.
///
/// Streaming I/O avoids buffering multi-hundred-MiB GPU or RAM state in heap `Vec<u8>`,
/// and `instance_id` disambiguates multiple devices of the same kind (e.g. dual audio).
pub trait VmStateCodec: Send + Sync {
    fn device_kind(&self) -> &'static str;
    fn instance_id(&self) -> String;
    fn state_version(&self) -> u32;

    /// Checks whether the device can currently be suspended (e.g. `reims-vgpu` refusal check).
    fn check_save_ready(&self) -> Result<(), VmmError> {
        Ok(())
    }

    /// Stops new guest/host queue work and drains in-flight completions prior to serialization.
    fn quiesce(&self) -> Result<(), VmmError>;

    /// Resumes normal device operation after save completes or is aborted.
    fn resume(&self) -> Result<(), VmmError>;

    fn save_to(&self, writer: &mut dyn Write) -> Result<(), VmmError>;
    fn load_from(&self, state_version: u32, reader: &mut dyn Read) -> Result<(), VmmError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arm64_vmstate_requires_explicit_pauth_policy() {
        let missing = VmStateHeader {
            magic: VMSTATE_MAGIC,
            schema_version: VMSTATE_SCHEMA_V1,
            contract_version: ContractVersion::V1_2,
            guest_arch: GuestArch::Arm64,
            vcpu_count: 8,
            ram_bytes: 16 * 1024 * 1024 * 1024,
            arm64_pauth_policy: None,
            disk_bindings: None,
        };
        assert!(missing.validate().is_err());

        let valid = VmStateHeader {
            arm64_pauth_policy: Some(PauthPolicy::NullCompat),
            ..missing
        };
        assert!(valid.validate().is_ok());
    }
}
