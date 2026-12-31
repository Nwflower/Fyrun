//! PCI host and GPU rollback-safe VMState codec wrappers for `Arm64Machine`.
use super::gpu::pci::ReimsGpuEndpoint;
use super::pci_header::PciHeader;
use super::pcie::PciHost;
use crate::gic::snapshot::{Reader, Writer};
use fyrun_types::{VmStateCodec, VmmError};
use std::io::{Read, Write};
use std::sync::Arc;

/// Wrapper skipping `quiesce()` during rollback when `ReimsGpu` is already quiesced.
pub(super) struct GpuRestoreProxy(pub Arc<ReimsGpuEndpoint>);

impl VmStateCodec for GpuRestoreProxy {
    fn device_kind(&self) -> &'static str {
        self.0.device_kind()
    }
    fn instance_id(&self) -> String {
        self.0.instance_id()
    }
    fn state_version(&self) -> u32 {
        self.0.state_version()
    }
    fn check_save_ready(&self) -> Result<(), VmmError> {
        self.0.check_save_ready()
    }
    fn quiesce(&self) -> Result<(), VmmError> {
        if self.0.is_quiesced() {
            return Ok(());
        }
        self.0.quiesce()
    }
    fn resume(&self) -> Result<(), VmmError> {
        if !self.0.is_quiesced() {
            return Ok(());
        }
        self.0.resume()
    }
    fn save_to(&self, writer: &mut dyn Write) -> Result<(), VmmError> {
        self.0.save_to(writer)
    }
    fn load_from(&self, version: u32, reader: &mut dyn Read) -> Result<(), VmmError> {
        self.0.load_from(version, reader)
    }
}

pub(super) struct PciStateCodec {
    pub host: Arc<PciHost>,
}

impl VmStateCodec for PciStateCodec {
    fn device_kind(&self) -> &'static str {
        "vmapple-pci-host"
    }
    fn instance_id(&self) -> String {
        "pci0".into()
    }
    fn state_version(&self) -> u32 {
        2
    }
    fn quiesce(&self) -> Result<(), VmmError> {
        Ok(())
    }
    fn resume(&self) -> Result<(), VmmError> {
        Ok(())
    }
    fn save_to(&self, writer: &mut dyn Write) -> Result<(), VmmError> {
        let headers = self.host.save_headers()?;
        let mut w = Writer::new();
        w.u32(headers.len() as u32);
        for (slot, header) in headers {
            w.u8(slot);
            w.u16(header.command);
            for bar in header.bars {
                w.u32(bar);
            }
            w.u8(header.line);
        }
        writer
            .write_all(&w.buf)
            .map_err(|e| VmmError::VmState(format!("write PCI state: {e}")))
    }
    fn load_from(&self, version: u32, reader: &mut dyn Read) -> Result<(), VmmError> {
        if version != 2 {
            return Err(VmmError::VmState(format!(
                "unsupported PCI state version {version}"
            )));
        }
        let mut bytes = Vec::new();
        reader
            .take(32 * 29 + 16)
            .read_to_end(&mut bytes)
            .map_err(|e| VmmError::VmState(format!("read PCI state: {e}")))?;
        let mut r = Reader::new(&bytes);
        let count = r.u32()? as usize;
        if count > 32 {
            return Err(VmmError::VmState("invalid PCI slot count".into()));
        }
        let mut headers = Vec::with_capacity(count);
        let mut previous: Option<u8> = None;
        for _ in 0..count {
            let slot = r.u8()?;
            if slot >= 32 || previous.is_some_and(|p| slot <= p) {
                return Err(VmmError::VmState("invalid PCI slot order".into()));
            }
            previous = Some(slot);
            let command = r.u16()?;
            let mut bars = [0u32; 6];
            for bar in &mut bars {
                *bar = r.u32()?;
            }
            let line = r.u8()?;
            headers.push((
                slot,
                PciHeader {
                    command,
                    bars,
                    line,
                },
            ));
        }
        if !r.finished() {
            return Err(VmmError::VmState("trailing bytes in PCI state".into()));
        }
        self.host
            .stage_headers(&headers)
            .map_err(|e| VmmError::VmState(format!("stage PCI state: {e}")))
    }
}

/// Fence the local IPC pump under the original VirtIO section identity.
pub(super) struct VsockCodec {
    pub device: Arc<fyrun_devices::virtio::VirtioPci>,
    pub bridge: Option<Arc<super::vsock::StreamBridge>>,
    pub rollback: bool,
}

impl VmStateCodec for VsockCodec {
    fn device_kind(&self) -> &'static str {
        self.device.device_kind()
    }
    fn instance_id(&self) -> String {
        self.device.instance_id()
    }
    fn state_version(&self) -> u32 {
        self.device.state_version()
    }
    fn check_save_ready(&self) -> Result<(), VmmError> {
        self.device.check_save_ready()
    }
    fn quiesce(&self) -> Result<(), VmmError> {
        self.device.quiesce()?;
        if let Some(bridge) = &self.bridge
            && let Err(err) = bridge.quiesce()
        {
            // The manager only unwinds codecs that successfully quiesced.
            self.device.resume().map_err(|resume| {
                VmmError::VmState(format!("{err}; vsock resume failed: {resume}"))
            })?;
            return Err(err);
        }
        Ok(())
    }
    fn resume(&self) -> Result<(), VmmError> {
        if let Some(bridge) = &self.bridge {
            bridge.resume()?;
        }
        self.device.resume()
    }
    fn save_to(&self, writer: &mut dyn Write) -> Result<(), VmmError> {
        self.device.save_to(writer)
    }
    fn load_from(&self, version: u32, reader: &mut dyn Read) -> Result<(), VmmError> {
        if !self.rollback {
            return self.device.load_from(version, reader);
        }
        // Only skip replay of an unchanged locally generated rollback section.
        // Otherwise a rejected cross-CID restore would reset the live stream.
        let mut current = Vec::new();
        self.device.save_to(&mut current)?;
        let mut backup = Vec::new();
        reader
            .take(current.len() as u64 + 1)
            .read_to_end(&mut backup)
            .map_err(|e| VmmError::VmState(format!("read vsock rollback: {e}")))?;
        if current == backup && version == self.state_version() {
            return Ok(());
        }
        self.device.load_from(version, &mut backup.as_slice())
    }
}
