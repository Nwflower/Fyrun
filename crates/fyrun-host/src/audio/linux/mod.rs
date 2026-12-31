mod alsa;
mod pcm_queue;
mod pipewire;
mod pipewire_abi;
mod selection;
mod spa_pod;
mod stream_format;

use super::engine::AudioDevice;
use super::ring::CaptureRing;
use super::{HostAudioDirection, HostAudioFormat, HostAudioStats};
use fyrun_types::VmmError;

pub(super) enum LinuxAudioDevice {
    PipeWire(pipewire::Stream),
    Alsa(AlsaDevice),
}

impl LinuxAudioDevice {
    pub(super) fn open(
        direction: HostAudioDirection,
        format: HostAudioFormat,
    ) -> Result<Self, VmmError> {
        format.validate()?;
        let setting = std::env::var_os("REIMS_LINUX_AUDIO");
        let mut failure = None;
        if selection::prefer_pipewire(setting.as_deref()) {
            match pipewire::Stream::open(direction, format) {
                Ok(device) => {
                    eprintln!("[fyrun-host] {direction:?} audio backend=PipeWire");
                    return Ok(Self::PipeWire(device));
                }
                Err(e) => {
                    eprintln!("[fyrun-host] PipeWire unavailable: {e}");
                    failure = Some(e);
                }
            }
        }
        let device = AlsaDevice::open(direction, format).map_err(|e| match failure {
            Some(pw) => VmmError::Device(format!("PipeWire: {pw}; ALSA: {e}")),
            None => e,
        })?;
        eprintln!("[fyrun-host] {direction:?} audio backend=ALSA");
        Ok(Self::Alsa(device))
    }

    fn active(&mut self) -> &mut dyn AudioDevice {
        match self {
            Self::PipeWire(device) => device,
            Self::Alsa(device) => device,
        }
    }
}

impl AudioDevice for LinuxAudioDevice {
    fn write(&mut self, pcm: &[u8]) -> Result<usize, VmmError> {
        self.active().write(pcm)
    }
    fn capture(
        &mut self,
        ring: &mut CaptureRing,
        stats: &mut HostAudioStats,
    ) -> Result<bool, VmmError> {
        self.active().capture(ring, stats)
    }
    fn close(&mut self) -> Result<(), VmmError> {
        self.active().close()
    }
}

pub(super) struct AlsaDevice {
    pcm: alsa::Pcm,
    packet: Vec<u8>,
}

impl AlsaDevice {
    pub(super) fn open(
        direction: HostAudioDirection,
        format: HostAudioFormat,
    ) -> Result<Self, VmmError> {
        let pcm = alsa::Pcm::open(direction, format)?;
        let packet = match direction {
            HostAudioDirection::Output => Vec::new(),
            HostAudioDirection::Input => vec![0; 1024 * format.frame_bytes()],
        };
        Ok(Self { pcm, packet })
    }
}

impl AudioDevice for AlsaDevice {
    fn write(&mut self, pcm: &[u8]) -> Result<usize, VmmError> {
        self.pcm.write(pcm)
    }

    fn capture(
        &mut self,
        ring: &mut CaptureRing,
        stats: &mut HostAudioStats,
    ) -> Result<bool, VmmError> {
        let (bytes, recovered) = self.pcm.read(&mut self.packet)?;
        if recovered {
            stats.capture_discontinuities = stats.capture_discontinuities.saturating_add(1);
        }
        if bytes > 0 {
            ring.push(&self.packet[..bytes], stats);
        }
        Ok(bytes > 0)
    }

    fn close(&mut self) -> Result<(), VmmError> {
        self.pcm.close()
    }
}

#[cfg(test)]
#[test]
#[ignore = "requires an isolated ALSA null default and an unavailable PipeWire remote"]
fn alsa_fallback_duplex() -> Result<(), VmmError> {
    let format = HostAudioFormat {
        sample_rate_hz: 48000,
        channels: 2,
        bits_per_sample: 16,
    };
    let mut output = LinuxAudioDevice::open(HostAudioDirection::Output, format)?;
    assert!(matches!(output, LinuxAudioDevice::Alsa(_)));
    assert_eq!(output.write(&[0; 1920])?, 480);
    let mut input = LinuxAudioDevice::open(HostAudioDirection::Input, format)?;
    assert!(matches!(input, LinuxAudioDevice::Alsa(_)));
    let mut ring = CaptureRing::new(format);
    assert!(input.capture(&mut ring, &mut HostAudioStats::default())?);
    assert_eq!(ring.read(1920).len(), 1920);
    input.close()?;
    output.close()
}
