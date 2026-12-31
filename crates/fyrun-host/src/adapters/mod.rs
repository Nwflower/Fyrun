#![forbid(unsafe_code)]
//! Safe adapters for host audio, network and entropy sources.

mod host_backends;
mod host_pcm;

use fyrun_types::VmmError;
pub use host_backends::{HostAudioBackend, HostNetBackend, HostRngBackend};

type Result<T> = std::result::Result<T, VmmError>;

fn device(why: impl ToString) -> VmmError {
    VmmError::Device(why.to_string())
}
