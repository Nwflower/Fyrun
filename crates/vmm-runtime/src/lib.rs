#![forbid(unsafe_code)]
//! Shared pure-Rust runtime adapters (host backends & JSON-lines control transport).

mod control_server;
mod host_backends;
mod host_pcm;

pub use control_server::{ControlServer, ControlServerConfig};
pub use host_backends::{HostAudioBackend, HostNetBackend, HostRngBackend};
use vmm_contracts::VmmError;

type Result<T> = std::result::Result<T, VmmError>;

fn device(why: impl ToString) -> VmmError {
    VmmError::Device(why.to_string())
}
