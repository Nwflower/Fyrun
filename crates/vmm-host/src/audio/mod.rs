//! One worker per independent, interleaved, signed little-endian PCM stream.
use vmm_contracts::VmmError;

pub(crate) mod engine;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod linux;
pub(crate) mod recovery;
pub(crate) mod ring;
#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) mod windows;

pub use engine::HostAudioStream;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostAudioDirection {
    Output,
    Input,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostAudioFormat {
    pub sample_rate_hz: u32,
    pub channels: u8,
    pub bits_per_sample: u8,
}

impl HostAudioFormat {
    pub fn validate(self) -> Result<(), VmmError> {
        if !matches!(self.channels, 1 | 2)
            || !matches!(self.bits_per_sample, 16 | 32)
            || !matches!(self.sample_rate_hz, 44100 | 48000)
        {
            return Err(VmmError::InvalidConfig(format!("unsupported PCM {self:?}")));
        }
        Ok(())
    }

    /// Size of one interleaved frame for a validated format.
    pub const fn frame_bytes(self) -> usize {
        self.channels as usize * (self.bits_per_sample as usize / 8)
    }
}

/// Cumulative counters across opens, in frames or events (never bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostAudioStats {
    pub output_frames: u64,
    pub input_frames: u64,
    pub output_buffer_full: u64,
    pub capture_overruns: u64,
    pub capture_discontinuities: u64,
}

impl HostAudioStream {
    /// Start a closed worker. Native resources are acquired by `open` on that worker.
    pub fn new() -> Result<Self, VmmError> {
        #[cfg(target_os = "linux")]
        use linux::LinuxAudioDevice as Native;
        #[cfg(windows)]
        use windows::WasapiDevice as Native;
        Self::spawn(|direction, format| Ok(Box::new(Native::open(direction, format)?)))
    }
}

#[cfg(test)]
mod tests;
