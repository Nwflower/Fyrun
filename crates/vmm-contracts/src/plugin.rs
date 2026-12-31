//! Cross-process hardware plugin (`RDBP v1`), declarative `TuningProfile`, and `virtio-vsock`
//! backend contracts (Layer 0, OS-agnostic).
//!
//! Security & licensing invariants:
//! - Community plugins execute ONLY as isolated external worker processes over `RDBP v1`
//!   (private SHM 2a arena + SPSC rings + OS event notifications) or as zero-code `TuningProfile`
//!   data. Third-party in-process `.dll`/`.so` loading, raw `GuestMemory` pointers, and JIT/MMU/IRQ
//!   hooks are strictly forbidden.
//! - Profiles NEVER mutate guest-visible ISA ID registers, memory layout, or `PauthPolicy`.

use serde::{Deserialize, Serialize};
use vmm_contracts_local::VmmError;

mod vmm_contracts_local {
    pub use crate::VmmError;
}

/// Wire protocol major version for the Reims Device Backend Protocol (`RDBP v1`).
pub const RDBP_ABI_MAJOR: u16 = 1;
/// Wire protocol minor version for `RDBP v1`.
pub const RDBP_ABI_MINOR: u16 = 0;
/// Fixed serialized size in bytes of a single [`RdbpDescriptor`].
pub const RDBP_DESCRIPTOR_BYTES: usize = 64;
/// Maximum allowed declarative `TuningProfile` JSON/TOML payload size (64 KiB).
pub const MAX_TUNING_PROFILE_BYTES: usize = 64 * 1024;
/// Maximum allowed `plugin:<id>` serialized VMState section payload (64 KiB).
pub const MAX_PLUGIN_VMSTATE_BYTES: usize = 64 * 1024;

/// Host CPU topology scheduling preference for vCPU and I/O worker threads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CpuAffinityPolicy {
    #[default]
    Auto,
    PerformancePreferred,
    EfficiencyPreferred,
    NumaLocal,
}

/// Upper bound on host x86-64 SIMD emission tier (always clamped to live host `CPUID`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HostSimdCap {
    #[default]
    Auto,
    Sse2,
    Avx2,
    Avx512,
}

/// Declarative, zero-code hardware optimization profile (`contributes.hardwareProfiles`).
///
/// Unknown fields are rejected to prevent silent typos or unauthorized policy keys.
/// Guest-visible semantics (`PauthPolicy`, `ID_AA64*`, guest memory map) are intentionally absent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuningProfile {
    pub schema: u32,
    pub id: String,
    #[serde(default)]
    pub vcpu_affinity: CpuAffinityPolicy,
    #[serde(default)]
    pub io_affinity: CpuAffinityPolicy,
    #[serde(default)]
    pub host_simd_cap: HostSimdCap,
    #[serde(default)]
    pub jit_code_cache_mib: Option<u32>,
    #[serde(default)]
    pub tlb_entries_per_vcpu: Option<u32>,
    #[serde(default)]
    pub audio_period_frames: Option<u32>,
    #[serde(default)]
    pub gpu_quirks: Vec<String>,
}

impl TuningProfile {
    pub const SCHEMA_V1: u32 = 1;

    /// Validates schema version, identifier hygiene, and safe numeric bounds.
    pub fn validate(&self) -> Result<(), VmmError> {
        if self.schema != Self::SCHEMA_V1 {
            return Err(VmmError::InvalidConfig(format!(
                "unsupported TuningProfile schema {}",
                self.schema
            )));
        }
        if self.id.is_empty()
            || self.id.len() > 96
            || !self
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        {
            return Err(VmmError::InvalidConfig(format!(
                "invalid TuningProfile id {:?}",
                self.id
            )));
        }
        if let Some(mib) = self.jit_code_cache_mib
            && !(16..=2048).contains(&mib)
        {
            return Err(VmmError::InvalidConfig(format!(
                "jit_code_cache_mib {mib} outside [16, 2048]"
            )));
        }
        if let Some(entries) = self.tlb_entries_per_vcpu
            && (!entries.is_power_of_two() || !(256..=65536).contains(&entries))
        {
            return Err(VmmError::InvalidConfig(format!(
                "tlb_entries_per_vcpu {entries} must be a power of two in [256, 65536]"
            )));
        }
        if let Some(frames) = self.audio_period_frames
            && !(64..=8192).contains(&frames)
        {
            return Err(VmmError::InvalidConfig(format!(
                "audio_period_frames {frames} outside [64, 8192]"
            )));
        }
        if self.gpu_quirks.len() > 64 {
            return Err(VmmError::InvalidConfig(
                "gpu_quirks exceeds 64 entries".into(),
            ));
        }
        for quirk in &self.gpu_quirks {
            if quirk.is_empty()
                || quirk.len() > 64
                || !quirk
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
            {
                return Err(VmmError::InvalidConfig(format!(
                    "invalid gpu quirk identifier {quirk:?}"
                )));
            }
        }
        Ok(())
    }
}

/// Device backend category exposed over `RDBP v1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[repr(u16)]
pub enum RdbpDeviceKind {
    AudioOutput = 1,
    AudioInput = 2,
    Net = 3,
    Usb = 4,
    Wlan = 5,
    Bluetooth = 6,
    Block = 7,
    Vsock = 8,
    ScanoutReadOnly = 9,
}

/// Capability feature flags negotiated during `RDBP v1` handshake (bitmask).
pub mod rdbp_features {
    /// Default private-SHM copy tier (2a): plugin never maps guest RAM.
    pub const PRIVATE_SHM_COPY: u64 = 1 << 0;
    /// Plugin supports deterministic `quiesce -> save -> validate_restore -> resume`.
    pub const VMSTATE_CODEC: u64 = 1 << 1;
    /// Plugin is stateless and may recover via device reset + link-down on restore/crash.
    pub const STATELESS_RESET: u64 = 1 << 2;
    /// Plugin supports batched descriptor submission with single event wakeup.
    pub const BATCH_DOORBELL: u64 = 1 << 3;
}

/// Control-channel handshake negotiated between `FyRun` and an isolated backend worker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RdbpHandshake {
    pub abi_major: u16,
    pub abi_minor: u16,
    pub kind: RdbpDeviceKind,
    pub plugin_id: String,
    pub plugin_version: String,
    pub features: u64,
    pub queue_count: u16,
    pub ring_depth: u16,
    pub arena_bytes: u32,
    pub worker_pid: u32,
}

impl RdbpHandshake {
    /// Validates ABI compatibility, queue geometry, and private SHM arena bounds.
    pub fn validate(&self) -> Result<(), VmmError> {
        if self.abi_major != RDBP_ABI_MAJOR {
            return Err(VmmError::Device(format!(
                "incompatible RDBP major version {} (expected {})",
                self.abi_major, RDBP_ABI_MAJOR
            )));
        }
        if self.plugin_id.is_empty() || self.plugin_id.len() > 96 {
            return Err(VmmError::InvalidConfig("invalid RDBP plugin_id".into()));
        }
        if self.queue_count == 0 || self.queue_count > 16 {
            return Err(VmmError::InvalidConfig(format!(
                "invalid RDBP queue_count {}",
                self.queue_count
            )));
        }
        if !self.ring_depth.is_power_of_two() || !(16..=4096).contains(&self.ring_depth) {
            return Err(VmmError::InvalidConfig(format!(
                "invalid RDBP ring_depth {}",
                self.ring_depth
            )));
        }
        if self.arena_bytes < 4096
            || !self.arena_bytes.is_multiple_of(4096)
            || self.arena_bytes > 64 * 1024 * 1024
        {
            return Err(VmmError::InvalidConfig(format!(
                "invalid RDBP arena_bytes {}",
                self.arena_bytes
            )));
        }
        if self.features & rdbp_features::PRIVATE_SHM_COPY == 0 {
            return Err(VmmError::Device(
                "RDBP v1 requires PRIVATE_SHM_COPY (2a) support".into(),
            ));
        }
        Ok(())
    }
}

/// Fixed 64-byte little-endian descriptor exchanged over `RDBP v1` SPSC submission/completion rings.
///
/// Always serialized explicitly with [`Self::to_le_bytes`] / [`Self::from_le_bytes`] so wire layout
/// never depends on Rust struct padding or host compiler ABI.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RdbpDescriptor {
    pub request_id: u64,
    pub epoch: u64,
    pub opcode: u16,
    pub flags: u16,
    pub region_id: u32,
    pub offset: u64,
    pub length: u32,
    pub queue_id: u16,
    pub status: u16,
    pub device_data: [u8; 24],
}

impl RdbpDescriptor {
    /// Serializes this descriptor into its exact 64-byte little-endian wire encoding.
    pub fn to_le_bytes(self) -> [u8; RDBP_DESCRIPTOR_BYTES] {
        let mut out = [0u8; RDBP_DESCRIPTOR_BYTES];
        out[0..8].copy_from_slice(&self.request_id.to_le_bytes());
        out[8..16].copy_from_slice(&self.epoch.to_le_bytes());
        out[16..18].copy_from_slice(&self.opcode.to_le_bytes());
        out[18..20].copy_from_slice(&self.flags.to_le_bytes());
        out[20..24].copy_from_slice(&self.region_id.to_le_bytes());
        out[24..32].copy_from_slice(&self.offset.to_le_bytes());
        out[32..36].copy_from_slice(&self.length.to_le_bytes());
        out[36..38].copy_from_slice(&self.queue_id.to_le_bytes());
        out[38..40].copy_from_slice(&self.status.to_le_bytes());
        out[40..64].copy_from_slice(&self.device_data);
        out
    }

    /// Decodes a 64-byte little-endian wire buffer into an [`RdbpDescriptor`].
    pub fn from_le_bytes(raw: &[u8; RDBP_DESCRIPTOR_BYTES]) -> Self {
        let mut device_data = [0u8; 24];
        device_data.copy_from_slice(&raw[40..64]);
        Self {
            request_id: u64::from_le_bytes([
                raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
            ]),
            epoch: u64::from_le_bytes([
                raw[8], raw[9], raw[10], raw[11], raw[12], raw[13], raw[14], raw[15],
            ]),
            opcode: u16::from_le_bytes([raw[16], raw[17]]),
            flags: u16::from_le_bytes([raw[18], raw[19]]),
            region_id: u32::from_le_bytes([raw[20], raw[21], raw[22], raw[23]]),
            offset: u64::from_le_bytes([
                raw[24], raw[25], raw[26], raw[27], raw[28], raw[29], raw[30], raw[31],
            ]),
            length: u32::from_le_bytes([raw[32], raw[33], raw[34], raw[35]]),
            queue_id: u16::from_le_bytes([raw[36], raw[37]]),
            status: u16::from_le_bytes([raw[38], raw[39]]),
            device_data,
        }
    }
}

/// Metadata recorded inside independent `VmStateSection` entries (`meta:runtime_profile` and
/// `plugin:<id>`) without breaking `VMSTATE_SCHEMA_V1` header compatibility.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginStateSectionMeta {
    pub plugin_id: String,
    pub abi_major: u16,
    pub state_version: u32,
    pub artifact_sha256: String,
    pub stateless: bool,
}

/// VirtIO-vsock endpoint identifier (`cid`, `port`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct VsockAddr {
    pub cid: u64,
    pub port: u32,
}

/// VirtIO-vsock stream packet operation code (VirtIO spec 5.10.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u16)]
pub enum VsockOp {
    Invalid = 0,
    Request = 1,
    Response = 2,
    Rst = 3,
    Shutdown = 4,
    Rw = 5,
    CreditUpdate = 6,
    CreditRequest = 7,
}

impl VsockOp {
    pub fn from_u16(raw: u16) -> Self {
        match raw {
            1 => Self::Request,
            2 => Self::Response,
            3 => Self::Rst,
            4 => Self::Shutdown,
            5 => Self::Rw,
            6 => Self::CreditUpdate,
            7 => Self::CreditRequest,
            _ => Self::Invalid,
        }
    }
}

/// OS-agnostic VirtIO-vsock packet handed across the Layer 3 `virtio-vsock` device boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VsockPacket {
    pub src: VsockAddr,
    pub dst: VsockAddr,
    pub op: VsockOp,
    pub flags: u32,
    pub buf_alloc: u32,
    pub fwd_cnt: u32,
    pub payload: Vec<u8>,
}

/// Non-blocking host backend contract for the `virtio-vsock` PCI device frontend (native Guest
/// Agent channel for clipboard, shared folders, and Guest driver capability negotiation).
pub trait VsockBackend: Send + Sync {
    /// Guest context ID (must be `>= 3`; `0` hypervisor, `1` reserved, `2` host).
    fn guest_cid(&self) -> u64;
    /// Delivers a guest-transmitted vsock packet to the host router without blocking vCPUs.
    fn send_packet(&self, packet: VsockPacket) -> Result<(), VmmError>;
    /// Polls the next host-to-guest packet (`Ok(None)` when queue is empty).
    fn recv_packet(&self) -> Result<Option<VsockPacket>, VmmError>;
    /// Resets host-side connection state on VirtIO device reset or restore.
    fn reset(&self) -> Result<(), VmmError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rdbp_descriptor_roundtrip_is_exact_64_bytes() {
        let desc = RdbpDescriptor {
            request_id: 0x0102_0304_0506_0708,
            epoch: 42,
            opcode: 7,
            flags: 3,
            region_id: 1,
            offset: 4096,
            length: 1500,
            queue_id: 2,
            status: 0,
            device_data: [0xAB; 24],
        };
        let raw = desc.to_le_bytes();
        assert_eq!(raw.len(), 64);
        assert_eq!(RdbpDescriptor::from_le_bytes(&raw), desc);
    }

    #[test]
    fn tuning_profile_validates_bounds_and_quirks() {
        let ok = TuningProfile {
            schema: TuningProfile::SCHEMA_V1,
            id: "community.intel.hybrid".into(),
            vcpu_affinity: CpuAffinityPolicy::PerformancePreferred,
            io_affinity: CpuAffinityPolicy::EfficiencyPreferred,
            host_simd_cap: HostSimdCap::Avx2,
            jit_code_cache_mib: Some(256),
            tlb_entries_per_vcpu: Some(4096),
            audio_period_frames: Some(256),
            gpu_quirks: vec!["vk.prefer_dedicated_transfer".into()],
        };
        assert!(ok.validate().is_ok());

        let mut bad_tlb = ok.clone();
        bad_tlb.tlb_entries_per_vcpu = Some(3000);
        assert!(bad_tlb.validate().is_err());

        let mut bad_quirk = ok;
        bad_quirk.gpu_quirks.push("bad quirk!".into());
        assert!(bad_quirk.validate().is_err());
    }

    #[test]
    fn rdbp_handshake_requires_private_shm_tier() {
        let mut hs = RdbpHandshake {
            abi_major: RDBP_ABI_MAJOR,
            abi_minor: RDBP_ABI_MINOR,
            kind: RdbpDeviceKind::Net,
            plugin_id: "community.net.tap".into(),
            plugin_version: "0.1.0".into(),
            features: rdbp_features::PRIVATE_SHM_COPY | rdbp_features::STATELESS_RESET,
            queue_count: 2,
            ring_depth: 256,
            arena_bytes: 2 * 1024 * 1024,
            worker_pid: 1234,
        };
        assert!(hs.validate().is_ok());
        hs.features = 0;
        assert!(hs.validate().is_err());
    }
}
