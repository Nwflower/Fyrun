//! Host workers stay below the machine assembly boundary. No device crate
//! needs to depend on a platform networking, entropy or audio API.
use crate::{Result, device, host_pcm};
use std::sync::{Mutex, MutexGuard};
use vmm_contracts::{AudioBackend, AudioDirection, AudioFormat};
use vmm_devices::virtio::{NetBackend, RngBackend, SendOutcome};
use vmm_host::{
    audio::{HostAudioDirection, HostAudioFormat, HostAudioStream},
    net::{HostNet, HostNetConfig, NetSend},
};

/// Owns the link. Shutdown also stops any host-side monitoring clones.
pub struct HostNetBackend(HostNet);
impl HostNetBackend {
    pub fn start(config: HostNetConfig) -> Result<Self> {
        HostNet::bind(config).map(Self::new)
    }
    pub fn new(net: HostNet) -> Self {
        Self(net)
    }
    pub fn shutdown(&self) -> Result<()> {
        self.0.shutdown()
    }
}
impl Drop for HostNetBackend {
    fn drop(&mut self) {
        if let Err(e) = self.shutdown() {
            eprintln!("network shutdown: {e}");
        }
    }
}
impl NetBackend for HostNetBackend {
    fn send(&self, frame: &[u8]) -> Result<SendOutcome> {
        Ok(match self.0.send_frame(frame)? {
            NetSend::Sent => SendOutcome::Sent,
            NetSend::WouldBlock => SendOutcome::WouldBlock,
        })
    }
    fn receive(&self) -> Result<Option<Vec<u8>>> {
        self.0.receive_frame()
    }
    fn link_up(&self) -> Result<bool> {
        Ok(self.0.link_up())
    }
    fn set_mac(&self, mac: [u8; 6]) -> Result<()> {
        self.0.set_mac(mac)
    }
}

pub struct HostAudioBackend {
    direction: AudioDirection,
    stream: HostAudioStream,
    // Serialize format replacement with conversion and its one worker call.
    format: Mutex<Option<HostAudioFormat>>,
}
impl HostAudioBackend {
    pub fn new(direction: AudioDirection) -> Result<Self> {
        Ok(Self {
            direction,
            stream: HostAudioStream::new()?,
            format: Mutex::default(),
        })
    }
    fn lock_format(&self) -> Result<MutexGuard<'_, Option<HostAudioFormat>>> {
        self.format
            .lock()
            .map_err(|_| device("machine lock poisoned"))
    }

    fn transfer(
        &self,
        direction: AudioDirection,
        f: impl FnOnce(HostAudioFormat) -> Result<usize>,
    ) -> Result<usize> {
        if self.direction != direction {
            return Err(device("wrong PCM direction"));
        }
        let guard = self.lock_format()?;
        f(guard.ok_or_else(|| device("closed PCM stream"))?)
    }
}
impl AudioBackend for HostAudioBackend {
    fn direction(&self) -> AudioDirection {
        self.direction
    }
    fn open_stream(&self, format: AudioFormat) -> Result<()> {
        let direction = match self.direction {
            AudioDirection::Output => HostAudioDirection::Output,
            AudioDirection::Input => HostAudioDirection::Input,
        };
        let host = HostAudioFormat {
            sample_rate_hz: format.sample_rate_hz,
            channels: format.channels,
            bits_per_sample: format.bits_per_sample,
        };
        host.validate()?;
        let mut current = self.lock_format()?;
        *current = None;
        self.stream.open(direction, host)?;
        *current = Some(host);
        Ok(())
    }
    fn close_stream(&self) -> Result<()> {
        let mut current = self.lock_format()?;
        if current.take().is_some() {
            self.stream.close()?;
        }
        Ok(())
    }
    fn write_frames(&self, pcm: &[u8]) -> Result<usize> {
        self.transfer(AudioDirection::Output, |format| {
            let data = &pcm[..host_pcm::whole_bytes(format, pcm.len())];
            if format.bits_per_sample == 16 {
                self.stream.write_frames(data)
            } else {
                self.stream.write_frames(&host_pcm::playback(data))
            }
        })
    }
    fn read_frames(&self, pcm: &mut [u8]) -> Result<usize> {
        self.transfer(AudioDirection::Input, |format| {
            let len = host_pcm::whole_bytes(format, pcm.len());
            let n = self.stream.read_frames(&mut pcm[..len])?;
            if n > len / format.frame_bytes() {
                return Err(device("invalid capture frame count"));
            }
            if format.bits_per_sample == 32 {
                host_pcm::capture(&mut pcm[..n * format.frame_bytes()]);
            }
            Ok(n)
        })
    }
}

pub struct HostRngBackend;
impl RngBackend for HostRngBackend {
    fn fill(&mut self, bytes: &mut [u8]) -> Result<()> {
        vmm_host::fill_random(bytes)
    }
}
