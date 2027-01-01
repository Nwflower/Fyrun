use super::*;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
#[repr(u8)]
pub(in crate::virtio) enum Phase {
    #[default]
    Idle,
    Configured,
    Prepared,
    Running,
    Stopped,
    Released,
}

#[derive(Default)]
pub(in crate::virtio) struct Pcm {
    pub phase: Phase,
    pub params: Option<Params>,
    pub progress: Option<Progress>,
}
pub(in crate::virtio) struct Progress {
    pub head: u16,
    pub size: usize,
    pub offset: usize,
    // TX bytes remain owned by the guest until used.idx is published.
    pub captured: Vec<u8>,
}
#[derive(Clone, Copy)]
pub(in crate::virtio) struct Params {
    pub buffer: u32,
    pub period: u32,
    pub channels: u8,
    pub format: PcmSampleFormat,
    pub rate: u8,
}
impl Params {
    pub fn parse(b: &[u8]) -> std::result::Result<Self, u32> {
        // Ignore the trailing padding byte (b[15]), matching QEMU virtio-snd.
        if b.len() != 16 {
            return Err(BAD_MSG);
        }
        let format = match b[13] {
            5 => PcmSampleFormat::S16Le,
            19 => PcmSampleFormat::Float32,
            _ => return Err(NOT_SUPP),
        };
        let p = Self {
            buffer: le32(b),
            period: le32(&b[4..]),
            channels: b[12],
            format,
            rate: b[14],
        };
        if le32(&b[8..]) != 0 || !matches!(p.channels, 1 | 2) || !matches!(p.rate, 6 | 7) {
            return Err(NOT_SUPP);
        }
        if p.buffer == 0
            || p.period == 0
            || !p.buffer.is_multiple_of(p.period)
            || !p.period.is_multiple_of(p.frame() as u32)
        {
            return Err(BAD_MSG);
        }
        if p.buffer as usize > queue::MAX_BYTES {
            return Err(NOT_SUPP);
        }
        Ok(p)
    }
    pub fn frame(self) -> usize {
        usize::from(self.channels) * usize::from(self.format.bits() / 8)
    }
    pub fn audio(self) -> AudioFormat {
        AudioFormat {
            sample_rate_hz: if self.rate == 6 { 44100 } else { 48000 },
            channels: self.channels,
            bits_per_sample: self.format.bits(),
        }
    }
}
impl Pcm {
    pub fn open(&self) -> bool {
        matches!(
            self.phase,
            Phase::Prepared | Phase::Running | Phase::Stopped
        )
    }
    pub fn active_format(&self) -> Option<AudioFormat> {
        self.params.filter(|_| self.open()).map(Params::audio)
    }
}
