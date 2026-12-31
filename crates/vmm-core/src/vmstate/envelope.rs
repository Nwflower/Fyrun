//! VMState v1 framing and read-only validation before restore.

use std::collections::BTreeSet;
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::Arc;

use super::stream::{
    MAX_NAME_BYTES, io_err, read_bounded_string, read_u32_le, read_u64_le, write_bounded_string,
    write_payload,
};
use vmm_contracts::{
    GuestArch, VMSTATE_MAGIC, VMSTATE_SCHEMA_V1, VmStateCodec, VmStateHeader, VmStateSection,
    VmmError,
};

/// Fixed 8-byte trailer magic validating complete, non-truncated snapshot streams.
pub const VMSTATE_FOOTER_MAGIC: [u8; 8] = *b"RVMMSEND";
const MAX_HEADER_BYTES: usize = 64 * 1024;
pub(super) const MAX_SECTIONS: usize = 4096;

/// Reads and validates the envelope [`VmStateHeader`] from a snapshot stream.
pub fn inspect_header<R: Read>(reader: &mut R) -> Result<VmStateHeader, VmmError> {
    let mut magic = [0u8; 8];
    reader
        .read_exact(&mut magic)
        .map_err(|e| io_err("read VMState magic", e))?;
    if magic != VMSTATE_MAGIC {
        return Err(VmmError::VmState("invalid VMState stream magic".into()));
    }
    let header_len = read_u32_le(reader, "header_len")? as usize;
    if header_len == 0 || header_len > MAX_HEADER_BYTES {
        return Err(VmmError::VmState(format!(
            "invalid VMState header length {header_len}"
        )));
    }
    let mut header_bytes = vec![0u8; header_len];
    reader
        .read_exact(&mut header_bytes)
        .map_err(|e| io_err("read VMState header", e))?;
    let header: VmStateHeader = serde_json::from_slice(&header_bytes)
        .map_err(|e| VmmError::VmState(format!("corrupt VMState header JSON: {e}")))?;
    header.validate()?;
    Ok(header)
}

fn verify_header_compatibility(
    expected: &VmStateHeader,
    loaded: &VmStateHeader,
) -> Result<(), VmmError> {
    if loaded.schema_version != VMSTATE_SCHEMA_V1 {
        return Err(VmmError::VmState(format!(
            "unsupported schema version {}",
            loaded.schema_version
        )));
    }
    let version_ok = loaded.contract_version == expected.contract_version
        || (expected.contract_version == vmm_contracts::ContractVersion::V1_3
            && loaded.contract_version == vmm_contracts::ContractVersion::V1_2);
    if !version_ok {
        return Err(VmmError::VmState(format!(
            "contract version mismatch: snapshot={:?} machine={:?}",
            loaded.contract_version, expected.contract_version
        )));
    }
    if loaded.guest_arch != expected.guest_arch {
        return Err(VmmError::VmState(format!(
            "guest_arch mismatch: snapshot={:?} machine={:?}",
            loaded.guest_arch, expected.guest_arch
        )));
    }
    if loaded.vcpu_count != expected.vcpu_count {
        return Err(VmmError::VmState(format!(
            "vcpu_count mismatch: snapshot={} machine={}",
            loaded.vcpu_count, expected.vcpu_count
        )));
    }
    if loaded.ram_bytes != expected.ram_bytes {
        return Err(VmmError::VmState(format!(
            "ram_bytes mismatch: snapshot={} machine={}",
            loaded.ram_bytes, expected.ram_bytes
        )));
    }
    if loaded.arm64_pauth_policy != expected.arm64_pauth_policy {
        let label = if expected.guest_arch == GuestArch::Arm64 {
            "ARM64 PAuth policy mismatch"
        } else {
            "arm64_pauth_policy mismatch"
        };
        return Err(VmmError::VmState(format!(
            "{label}: snapshot={:?} machine={:?}",
            loaded.arm64_pauth_policy, expected.arm64_pauth_policy
        )));
    }
    Ok(())
}

pub(super) struct VerifiedSection<'a> {
    pub codec: &'a dyn VmStateCodec,
    pub section: VmStateSection,
    pub payload_offset: u64,
}

pub(super) fn write_envelope<W: Write + Seek>(
    writer: &mut W,
    header: &VmStateHeader,
    devices: &[Arc<dyn VmStateCodec>],
) -> Result<Vec<VmStateSection>, VmmError> {
    writer
        .write_all(&VMSTATE_MAGIC)
        .map_err(|e| io_err("write VMState magic", e))?;
    let header_json = serde_json::to_vec(header)
        .map_err(|e| VmmError::VmState(format!("serialize VMStateHeader: {e}")))?;
    if header_json.len() > MAX_HEADER_BYTES {
        return Err(VmmError::VmState("serialized header exceeds limit".into()));
    }
    let header_len = u32::try_from(header_json.len())
        .map_err(|_| VmmError::VmState("header length overflow".into()))?;
    writer
        .write_all(&header_len.to_le_bytes())
        .map_err(|e| io_err("write header_len", e))?;
    writer
        .write_all(&header_json)
        .map_err(|e| io_err("write header_json", e))?;

    let count = u32::try_from(devices.len())
        .map_err(|_| VmmError::VmState("device count overflow".into()))?;
    writer
        .write_all(&count.to_le_bytes())
        .map_err(|e| io_err("write section_count", e))?;

    let mut sections = Vec::with_capacity(devices.len());
    for codec in devices {
        let kind = codec.device_kind();
        let instance_id = codec.instance_id();
        let state_version = codec.state_version();
        write_bounded_string(writer, kind, "device_kind")?;
        write_bounded_string(writer, &instance_id, "instance_id")?;
        writer
            .write_all(&state_version.to_le_bytes())
            .map_err(|e| io_err("write state_version", e))?;

        let payload_len = write_payload(writer, codec.as_ref())?;
        sections.push(VmStateSection {
            device_kind: kind.to_owned(),
            instance_id,
            state_version,
            payload_len,
        });
    }

    writer
        .write_all(&VMSTATE_FOOTER_MAGIC)
        .map_err(|e| io_err("write footer magic", e))?;
    writer.flush().map_err(|e| io_err("flush VMState", e))?;
    Ok(sections)
}

pub(super) fn verify_envelope<'a, R: Read + Seek>(
    reader: &mut R,
    expected_header: &VmStateHeader,
    devices: &'a [Arc<dyn VmStateCodec>],
) -> Result<Vec<VerifiedSection<'a>>, VmmError> {
    let start_pos = reader
        .stream_position()
        .map_err(|e| io_err("query stream start", e))?;
    let stream_end = reader
        .seek(SeekFrom::End(0))
        .map_err(|e| io_err("query stream end", e))?;
    reader
        .seek(SeekFrom::Start(start_pos))
        .map_err(|e| io_err("seek stream start", e))?;

    let loaded_header = inspect_header(reader)?;
    verify_header_compatibility(expected_header, &loaded_header)?;
    let section_count = read_u32_le(reader, "section_count")? as usize;
    if section_count > MAX_SECTIONS {
        return Err(VmmError::VmState(format!(
            "section count {section_count} exceeds limit {MAX_SECTIONS}"
        )));
    }

    let mut seen_keys: BTreeSet<(String, String)> = BTreeSet::new();
    let mut verified = Vec::with_capacity(section_count);
    for _ in 0..section_count {
        let device_kind = read_bounded_string(reader, "device_kind", MAX_NAME_BYTES)?;
        let instance_id = read_bounded_string(reader, "instance_id", MAX_NAME_BYTES)?;
        let state_version = read_u32_le(reader, "state_version")?;
        let payload_len = read_u64_le(reader, "payload_len")?;

        let codec = devices
            .iter()
            .find(|d| d.device_kind() == device_kind && d.instance_id() == instance_id)
            .ok_or_else(|| {
                VmmError::VmState(format!(
                    "unknown VMState section ({device_kind}, {instance_id})"
                ))
            })?;
        if !seen_keys.insert((device_kind.clone(), instance_id.clone())) {
            return Err(VmmError::VmState(format!(
                "duplicate VMState section ({device_kind}, {instance_id})"
            )));
        }

        let payload_offset = reader
            .stream_position()
            .map_err(|e| io_err("query payload offset", e))?;
        let next_pos = payload_offset
            .checked_add(payload_len)
            .ok_or_else(|| VmmError::VmState("section payload length overflow".into()))?;
        if next_pos > stream_end {
            return Err(VmmError::VmState(format!(
                "truncated VMState section ({device_kind}, {instance_id})"
            )));
        }
        reader
            .seek(SeekFrom::Start(next_pos))
            .map_err(|e| io_err("skip section payload", e))?;

        verified.push(VerifiedSection {
            codec: codec.as_ref(),
            section: VmStateSection {
                device_kind,
                instance_id,
                state_version,
                payload_len,
            },
            payload_offset,
        });
    }

    for codec in devices {
        let key = (codec.device_kind().to_owned(), codec.instance_id());
        if !seen_keys.contains(&key) {
            return Err(VmmError::VmState(format!(
                "missing VMState section for registered device ({}, {})",
                key.0, key.1
            )));
        }
    }

    let mut footer = [0u8; 8];
    reader
        .read_exact(&mut footer)
        .map_err(|e| io_err("read VMState footer magic", e))?;
    if footer != VMSTATE_FOOTER_MAGIC {
        return Err(VmmError::VmState(
            "corrupt or truncated VMState footer".into(),
        ));
    }
    let mut trailing = [0u8; 1];
    if reader
        .read(&mut trailing)
        .map_err(|e| io_err("read VMState trailing probe", e))?
        != 0
    {
        return Err(VmmError::VmState(
            "trailing bytes after VMState footer".into(),
        ));
    }
    Ok(verified)
}
