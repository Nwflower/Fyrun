//! Bounded callbacks. Implementations must not synchronously call back into the device.
use super::{Result, awdl, station};
use crate::virtio::{NetBackend, SendOutcome};

pub const MAX_BACKEND_STATE: usize = 65536;

/// State is opaque, deterministic and bounded by the supplied slice. Validation is
/// side-effect free. Once validated while quiesced, commit must be infallible,
/// even when restoring several USB ports in one controller transaction.
pub trait WirelessState: Send + Sync {
    fn check_save_ready(&self) -> Result<()>;
    fn quiesce(&self) -> Result<()>;
    fn save_state(&self, output: &mut [u8]) -> Result<usize>;
    fn validate_state(&self, bytes: &[u8]) -> Result<()>;
    fn load_state(&self, validated: &[u8]);
    fn resume(&self) -> Result<()>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Wifi,
    Awdl,
}
/// RWLN v1 guest-visible fields. Optional HE data is queried separately via
/// [`WlanBackend::awdl_he_capabilities`] to preserve existing struct literals.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct AwdlCapabilities {
    pub channels: u32,
    pub ht: [u8; 26],
    pub vht: [u8; 12],
}

/// All data operations are nonblocking. After WouldBlock or an empty queue
/// the adapter calls ReimsWlan::wake when work can progress.
pub trait WlanBackend: NetBackend + WirelessState {
    fn awdl_capabilities(&self) -> Option<AwdlCapabilities>;
    /// Optional host metadata for an AWDL link. No HE registers exist in v1.
    fn awdl_he_capabilities(&self) -> Option<awdl::HeCapabilities<'_>> {
        None
    }
    fn start(&self, side: Side) -> Result<()>;
    fn stop(&self, side: Side) -> Result<()>;
    fn reset(&self) -> Result<()>;
    fn link(&self, up: bool) -> Result<()>;
    fn driver(&self, word: u32) -> Result<()>;
    fn request(&self, id: u32, request: station::Request<'_>) -> Result<SendOutcome>;
    fn event(&self) -> Result<Option<(u32, station::Event)>>;
    fn awdl_request(&self, id: u32, request: awdl::Request<'_>) -> Result<SendOutcome>;
    fn awdl_event(&self) -> Result<Option<(u32, awdl::Event)>>;
    fn awdl_send(&self, frame: &[u8]) -> Result<SendOutcome>;
    fn awdl_receive(&self) -> Result<Option<Vec<u8>>>;
}

/// Read may split or coalesce controller packets. Write accepts one complete
/// H4 packet atomically. Signal xHCI wake(port) when input becomes available.
pub trait BtBackend: WirelessState {
    fn read(&self, dst: &mut [u8]) -> Result<usize>;
    fn write(&self, packet: &[u8]) -> Result<()>;
    fn reset(&self) -> Result<()>;
}
