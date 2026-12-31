//! Deterministic, host-independent Layer 3 backends for the ARM64 `vmapple` machine.
use fyrun_devices::virtio::{NetBackend, RngBackend, SendOutcome};
use fyrun_devices::wireless::{AwdlCapabilities, Side, WirelessState, WlanBackend, awdl, station};
use fyrun_storage::MemoryImageBackend;
use fyrun_types::{AudioBackend, AudioDirection, AudioFormat, BlockBackend, BlockCaps, VmmError};
use std::sync::{Arc, Mutex};

pub const DISK_SECTORS: usize = 64;

impl super::Arm64MachineBackends {
    /// Select a native GPU. The machine supplies its own PCI, RAM and interrupt topology.
    ///
    /// # Safety
    /// The library must satisfy [super::NativeArm64GpuLibrary::new]'s ABI contract.
    #[allow(unsafe_code)]
    pub unsafe fn with_native_gpu_library(
        mut self,
        library: Arc<fyrun_host::HostLibrary>,
        options: super::NativeArm64GpuOptions,
    ) -> Result<Self, VmmError> {
        if self.gpu_backend_factory.is_some() || self.native_gpu.is_some() {
            return Err(VmmError::InvalidConfig(
                "multiple ARM64 GPU backends".into(),
            ));
        }
        // SAFETY: Caller guarantees the trusted reims_vgpu.h ABI.
        self.native_gpu = Some(unsafe { super::NativeArm64GpuLibrary::new(library, options) }?);
        Ok(self)
    }
}

/// Deterministic 512-byte-sector disk image used by NVMe and VirtIO-Blk smoke tests.
pub fn deterministic_disk_bytes(sectors: usize) -> Vec<u8> {
    let mut bytes = vec![0u8; sectors * 512];
    for (index, byte) in bytes.iter_mut().enumerate() {
        let sector = index / 512;
        *byte = ((sector.wrapping_mul(29) + index % 512) % 251) as u8;
    }
    let magic = b"FYRUN-ARM64-DISK-OK\0";
    if bytes.len() >= magic.len() {
        bytes[..magic.len()].copy_from_slice(magic);
    }
    bytes
}

struct DeterministicDisk {
    image: MemoryImageBackend,
}

impl BlockBackend for DeterministicDisk {
    fn caps(&self) -> BlockCaps {
        let mut caps = self.image.caps();
        caps.supports_flush = true;
        caps
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), VmmError> {
        self.image.read_at(offset, buf)
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<(), VmmError> {
        self.image.write_at(offset, buf)
    }
    fn flush(&self) -> Result<(), VmmError> {
        Ok(())
    }
    fn discard(&self, offset: u64, len: u64) -> Result<(), VmmError> {
        self.image.discard(offset, len)
    }
}

pub fn deterministic_disk_backend() -> Result<Arc<dyn BlockBackend>, VmmError> {
    let bytes = deterministic_disk_bytes(DISK_SECTORS);
    Ok(Arc::new(DeterministicDisk {
        image: MemoryImageBackend::new(bytes)?,
    }))
}

#[derive(Default)]
pub struct LoopbackNet {
    mac: Mutex<[u8; 6]>,
    sent: Mutex<Vec<Vec<u8>>>,
}

impl LoopbackNet {
    pub fn sent_frames(&self) -> Result<Vec<Vec<u8>>, VmmError> {
        self.sent
            .lock()
            .map(|frames| frames.clone())
            .map_err(|_| VmmError::Device("net backend lock poisoned".into()))
    }
}

impl NetBackend for LoopbackNet {
    fn send(&self, frame: &[u8]) -> Result<SendOutcome, VmmError> {
        self.sent
            .lock()
            .map_err(|_| VmmError::Device("net backend lock poisoned".into()))?
            .push(frame.to_vec());
        Ok(SendOutcome::Sent)
    }
    fn receive(&self) -> Result<Option<Vec<u8>>, VmmError> {
        Ok(None)
    }
    fn link_up(&self) -> Result<bool, VmmError> {
        Ok(true)
    }
    fn set_mac(&self, mac: [u8; 6]) -> Result<(), VmmError> {
        *self
            .mac
            .lock()
            .map_err(|_| VmmError::Device("net backend lock poisoned".into()))? = mac;
        Ok(())
    }
}

pub struct DeterministicRng {
    state: u64,
}

impl Default for DeterministicRng {
    fn default() -> Self {
        Self {
            state: 0x9e37_79b9_7f4a_7c15,
        }
    }
}

impl RngBackend for DeterministicRng {
    fn fill(&mut self, bytes: &mut [u8]) -> Result<(), VmmError> {
        for byte in bytes {
            self.state = self
                .state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            *byte = (self.state >> 33) as u8;
        }
        Ok(())
    }
}

pub struct NullAudio {
    direction: AudioDirection,
    format: Mutex<Option<AudioFormat>>,
}

impl NullAudio {
    pub fn new(direction: AudioDirection) -> Self {
        Self {
            direction,
            format: Mutex::new(None),
        }
    }

    fn frame_bytes(format: AudioFormat) -> usize {
        usize::from(format.channels) * usize::from(format.bits_per_sample) / 8
    }
}

impl AudioBackend for NullAudio {
    fn direction(&self) -> AudioDirection {
        self.direction
    }
    fn open_stream(&self, format: AudioFormat) -> Result<(), VmmError> {
        if format.channels == 0 || !matches!(format.bits_per_sample, 16 | 32) {
            return Err(VmmError::InvalidConfig("invalid audio format".into()));
        }
        *self
            .format
            .lock()
            .map_err(|_| VmmError::Device("audio lock poisoned".into()))? = Some(format);
        Ok(())
    }
    fn write_frames(&self, pcm_bytes: &[u8]) -> Result<usize, VmmError> {
        let guard = self
            .format
            .lock()
            .map_err(|_| VmmError::Device("audio lock poisoned".into()))?;
        let Some(format) = *guard else {
            return Err(VmmError::Device("audio stream closed".into()));
        };
        let frame = Self::frame_bytes(format);
        if frame == 0 {
            return Ok(0);
        }
        Ok(pcm_bytes.len() / frame)
    }
    fn read_frames(&self, pcm_bytes: &mut [u8]) -> Result<usize, VmmError> {
        pcm_bytes.fill(0);
        self.write_frames(pcm_bytes)
    }
    fn close_stream(&self) -> Result<(), VmmError> {
        *self
            .format
            .lock()
            .map_err(|_| VmmError::Device("audio lock poisoned".into()))? = None;
        Ok(())
    }
}

#[derive(Default)]
pub struct LoopbackWlan {
    link: Mutex<bool>,
}

impl WirelessState for LoopbackWlan {
    fn check_save_ready(&self) -> Result<(), VmmError> {
        Ok(())
    }
    fn quiesce(&self) -> Result<(), VmmError> {
        Ok(())
    }
    fn save_state(&self, _output: &mut [u8]) -> Result<usize, VmmError> {
        Ok(0)
    }
    fn validate_state(&self, bytes: &[u8]) -> Result<(), VmmError> {
        if bytes.is_empty() {
            Ok(())
        } else {
            Err(VmmError::Unsupported("invalid WLAN backend state"))
        }
    }
    fn load_state(&self, _validated: &[u8]) {}
    fn resume(&self) -> Result<(), VmmError> {
        Ok(())
    }
}

impl NetBackend for LoopbackWlan {
    fn send(&self, _frame: &[u8]) -> Result<SendOutcome, VmmError> {
        Ok(SendOutcome::Sent)
    }
    fn receive(&self) -> Result<Option<Vec<u8>>, VmmError> {
        Ok(None)
    }
    fn link_up(&self) -> Result<bool, VmmError> {
        self.link
            .lock()
            .map(|link| *link)
            .map_err(|_| VmmError::Device("wlan lock poisoned".into()))
    }
    fn set_mac(&self, _mac: [u8; 6]) -> Result<(), VmmError> {
        Ok(())
    }
}

impl WlanBackend for LoopbackWlan {
    fn awdl_capabilities(&self) -> Option<AwdlCapabilities> {
        None
    }
    fn start(&self, _side: Side) -> Result<(), VmmError> {
        Ok(())
    }
    fn stop(&self, _side: Side) -> Result<(), VmmError> {
        Ok(())
    }
    fn reset(&self) -> Result<(), VmmError> {
        Ok(())
    }
    fn link(&self, up: bool) -> Result<(), VmmError> {
        *self
            .link
            .lock()
            .map_err(|_| VmmError::Device("wlan lock poisoned".into()))? = up;
        Ok(())
    }
    fn driver(&self, _word: u32) -> Result<(), VmmError> {
        Ok(())
    }
    fn request(&self, _id: u32, _request: station::Request<'_>) -> Result<SendOutcome, VmmError> {
        Ok(SendOutcome::Sent)
    }
    fn event(&self) -> Result<Option<(u32, station::Event)>, VmmError> {
        Ok(None)
    }
    fn awdl_request(&self, _id: u32, _request: awdl::Request<'_>) -> Result<SendOutcome, VmmError> {
        Ok(SendOutcome::Sent)
    }
    fn awdl_event(&self) -> Result<Option<(u32, awdl::Event)>, VmmError> {
        Ok(None)
    }
    fn awdl_send(&self, _frame: &[u8]) -> Result<SendOutcome, VmmError> {
        Ok(SendOutcome::Sent)
    }
    fn awdl_receive(&self) -> Result<Option<Vec<u8>>, VmmError> {
        Ok(None)
    }
}
