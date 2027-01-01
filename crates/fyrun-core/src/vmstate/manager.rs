//! Device registration and the ordering of VMState operations.

use std::io::{Read, Seek, Write};
use std::sync::Arc;

use fyrun_types::{VmStateCodec, VmStateHeader, VmStateSection, VmmError};

use super::envelope::{MAX_SECTIONS, verify_envelope, write_envelope};
use super::stream::{MAX_NAME_BYTES, load_payload};
use super::transaction::QuiesceGuard;

/// Deterministic streaming snapshot orchestrator for a machine's registered devices.
pub struct VmStateManager {
    expected_header: VmStateHeader,
    devices: Vec<Arc<dyn VmStateCodec>>,
}

impl VmStateManager {
    pub fn new(expected_header: VmStateHeader) -> Result<Self, VmmError> {
        expected_header.validate()?;
        Ok(Self {
            expected_header,
            devices: Vec::new(),
        })
    }

    pub fn header(&self) -> &VmStateHeader {
        &self.expected_header
    }

    pub fn device_count(&self) -> usize {
        self.devices.len()
    }

    /// Registers a device codec, rejecting duplicate `(device_kind, instance_id)` keys.
    pub fn register(&mut self, codec: Arc<dyn VmStateCodec>) -> Result<(), VmmError> {
        if self.devices.len() >= MAX_SECTIONS {
            return Err(VmmError::VmState(format!(
                "device count exceeds limit {MAX_SECTIONS}"
            )));
        }
        let kind = codec.device_kind();
        let id = codec.instance_id();
        if kind.is_empty() || kind.len() > MAX_NAME_BYTES {
            return Err(VmmError::VmState(format!("invalid device_kind {kind:?}")));
        }
        if id.is_empty() || id.len() > MAX_NAME_BYTES {
            return Err(VmmError::VmState(format!("invalid instance_id {id:?}")));
        }
        if self
            .devices
            .iter()
            .any(|d| d.device_kind() == kind && d.instance_id() == id)
        {
            return Err(VmmError::VmState(format!(
                "duplicate VMState codec registered for ({kind}, {id})"
            )));
        }
        self.devices.push(codec);
        self.devices.sort_by(|a, b| {
            (a.device_kind(), a.instance_id()).cmp(&(b.device_kind(), b.instance_id()))
        });
        Ok(())
    }

    /// Runs `check_save_ready` across all devices, quiesces, streams sections, and resumes.
    pub fn save<W: Write + Seek>(&self, writer: &mut W) -> Result<Vec<VmStateSection>, VmmError> {
        self.save_with_prepare(writer, |h| Ok((h.clone(), ())))
    }

    /// Like [`Self::save`], but runs `prepare` after all devices have passed
    /// `check_save_ready` and quiesced, keeping the returned guard alive until
    /// envelope serialization completes (before devices resume).
    pub fn save_with_prepare<W: Write + Seek, G>(
        &self,
        writer: &mut W,
        prepare: impl FnOnce(&VmStateHeader) -> Result<(VmStateHeader, G), VmmError>,
    ) -> Result<Vec<VmStateSection>, VmmError> {
        self.expected_header.validate()?;
        if self.devices.len() > MAX_SECTIONS {
            return Err(VmmError::VmState(format!(
                "device count {} exceeds limit {MAX_SECTIONS}",
                self.devices.len()
            )));
        }
        for codec in &self.devices {
            codec.check_save_ready()?;
        }
        let guard = QuiesceGuard::quiesce_all(&self.devices)?;
        guard.save(|| {
            let (header, _hold) = prepare(&self.expected_header)?;
            header.validate()?;
            write_envelope(writer, &header, &self.devices)
        })
    }

    /// Validate the full envelope before stopping devices. Once loading begins,
    /// an error or unwind leaves all participants quiesced.
    pub fn restore<R: Read + Seek>(&self, reader: &mut R) -> Result<Vec<VmStateSection>, VmmError> {
        let verified = verify_envelope(reader, &self.expected_header, &self.devices)?;
        let guard = QuiesceGuard::quiesce_all(&self.devices)?;
        guard.restore(|| {
            let mut sections = Vec::with_capacity(verified.len());
            for item in verified {
                load_payload(reader, item.payload_offset, &item.section, item.codec)?;
                sections.push(item.section);
            }
            Ok(sections)
        })
    }
}
