//! USB Audio 1.0 / 2.0. The guest controls master gain independently per path.
use super::{
    Result, UsbDeviceBackend, UsbError, UsbResult, UsbSpeed,
    backend::reply,
    uac_descriptors as desc,
    wire::{Wire, invalid},
};
use vmm_contracts::{AudioBackend, AudioDirection, AudioFormat};

#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
pub enum AudioClass {
    #[default]
    Uac1,
    Uac2,
}

const FORMAT: AudioFormat = AudioFormat {
    sample_rate_hz: 48000,
    channels: 2,
    bits_per_sample: 16,
};
const MIN: i16 = -96 * 256;
const STEP: i16 = 256;

#[derive(Default)]
struct Stream {
    backend: Option<Box<dyn AudioBackend>>,
    open: bool,
}
impl Stream {
    fn enable(&mut self, enabled: bool) -> UsbResult<()> {
        if self.open == enabled {
            return Ok(());
        }
        if let Some(b) = &self.backend {
            if enabled {
                b.open_stream(FORMAT)
            } else {
                b.close_stream()
            }
            .map_err(|_| UsbError::Transaction)?;
            self.open = enabled;
        }
        Ok(())
    }
}
impl Drop for Stream {
    fn drop(&mut self) {
        if let Err(e) = self.enable(false) {
            eprintln!("USB audio close: {e:?}");
        }
    }
}

#[derive(Default)]
pub struct UsbAudioDevice {
    class: AudioClass,
    configured: bool,
    active: [bool; 2],
    muted: [bool; 2],
    volume: [i16; 2],
    streams: [Stream; 2],
}

impl UsbAudioDevice {
    /// Absent output consumes PCM, absent input supplies silence.
    pub fn new(
        class: AudioClass,
        playback: Option<Box<dyn AudioBackend>>,
        capture: Option<Box<dyn AudioBackend>>,
    ) -> UsbResult<Self> {
        if playback
            .as_ref()
            .is_some_and(|b| b.direction() != AudioDirection::Output)
            || capture
                .as_ref()
                .is_some_and(|b| b.direction() != AudioDirection::Input)
        {
            return Err(UsbError::Transaction);
        }
        Ok(Self {
            class,
            streams: [playback, capture].map(|backend| Stream {
                backend,
                open: false,
            }),
            ..Self::default()
        })
    }

    fn configure(&mut self, configured: bool) -> UsbResult<()> {
        for (index, stream) in self.streams.iter_mut().enumerate() {
            stream.enable(false)?;
            self.active[index] = false;
        }
        self.configured = configured;
        Ok(())
    }

    pub(in crate::usb) fn can_restore(&self, old: &Self) -> bool {
        self.class == old.class
    }
    // A failed close leaves all guest fields and backend owners intact. Any
    // already closed stream reopens on its first post-rollback packet.
    pub(in crate::usb) fn prepare_restore(&self, old: &mut Self) -> Result<()> {
        for i in 0..2 {
            if !self.active[i] {
                old.streams[i]
                    .enable(false)
                    .map_err(|_| crate::usb::fault("audio close during restore"))?;
            }
        }
        Ok(())
    }
    pub(in crate::usb) fn restore_streams(&mut self, old: &mut Self) {
        std::mem::swap(&mut self.streams, &mut old.streams);
    }
    fn feature(&mut self, s: [u8; 8], data: &mut [u8]) -> UsbResult<usize> {
        let v2 = self.class == AudioClass::Uac2;
        let len = u16::from_le_bytes([s[6], s[7]]) as usize;
        if !self.configured || s[2] != 0 || s[4] != 0 {
            return Err(UsbError::Stall);
        }
        if v2 && s[5] == 7 && s[3] == 1 && s[0] == 0xa1 {
            let rate = FORMAT.sample_rate_hz.to_le_bytes();
            return match s[1] {
                1 => Ok(reply(data, len, &rate)),
                2 => Ok(reply(
                    data,
                    len,
                    &[&[1, 0][..], &rate, &rate, &[0; 4]].concat(),
                )),
                _ => Err(UsbError::Stall),
            };
        }
        let i = match s[5] {
            2 => 0,
            5 => 1,
            _ => return Err(UsbError::Stall),
        };
        let cur = if v2 { 1 } else { 0x81 };
        let vol = self.volume[i].to_le_bytes();
        let mute = [self.muted[i] as u8];
        let bytes: &[u8] = match (s[0], s[1], s[3]) {
            (0x21, 1, 1) if len == 1 && data.first().is_some_and(|&b| b <= 1) => {
                self.muted[i] = data[0] != 0;
                return Ok(1);
            }
            (0x21, 1, 2) if len == 2 && data.len() >= 2 => {
                let v = i16::from_le_bytes([data[0], data[1]]);
                self.volume[i] = match v {
                    i16::MIN if v2 => i16::MIN,
                    MIN..=0 if v2 => ((v - STEP / 2) / STEP) * STEP,
                    MIN..=0 if v % STEP == 0 => v,
                    _ => return Err(UsbError::Stall),
                };
                return Ok(2);
            }
            (0xa1, r, 1) if r == cur => &mute,
            (0xa1, r, 2) if r == cur => &vol,
            (0xa1, 0x82, 2) if !v2 => &MIN.to_le_bytes(),
            (0xa1, 0x83, 2) if !v2 => &[0, 0],
            (0xa1, 0x84, 2) if !v2 => &STEP.to_le_bytes(),
            (0xa1, 2, 2) if v2 => &[1, 0, 0, 0xa0, 0, 0, 0, 1],
            _ => return Err(UsbError::Stall),
        };
        Ok(reply(data, len, bytes))
    }
    fn gain(&self, i: usize, pcm: &mut [u8]) {
        if self.muted[i] || self.volume[i] == i16::MIN {
            pcm.fill(0);
        } else if self.volume[i] != 0 {
            let gain = 10f64.powf(f64::from(self.volume[i]) / 5120.);
            for sample in pcm.as_chunks_mut::<2>().0 {
                *sample =
                    ((f64::from(i16::from_le_bytes(*sample)) * gain).round() as i16).to_le_bytes();
            }
        }
    }
}

impl UsbDeviceBackend for UsbAudioDevice {
    fn speed(&self) -> UsbSpeed {
        UsbSpeed::Full
    }
    fn hotplug(&mut self) -> UsbResult<()> {
        Ok(())
    }
    fn unplug(&mut self) -> UsbResult<()> {
        self.reset()
    }
    fn cancel(&mut self, _: Option<u8>) -> UsbResult<()> {
        Ok(())
    }
    fn reset(&mut self) -> UsbResult<()> {
        self.configure(false)?;
        self.muted = [false; 2];
        self.volume = [0; 2];
        Ok(())
    }
    fn bulk(&mut self, _: u8, _: &mut [u8]) -> UsbResult<usize> {
        Err(UsbError::Stall)
    }
    fn interrupt(&mut self, _: u8, _: &mut [u8]) -> UsbResult<usize> {
        Err(UsbError::Stall)
    }
    fn control(&mut self, s: [u8; 8], data: &mut [u8]) -> UsbResult<usize> {
        let len = u16::from_le_bytes([s[6], s[7]]) as usize;
        let index = u16::from_le_bytes([s[4], s[5]]);
        let val = u16::from_le_bytes([s[2], s[3]]);
        let response: &[u8] = match (s[0], s[1], val, index) {
            (0x80, 6, 0x100, 0) => &desc::device(self.class),
            (0x80, 6, 0x200, 0) => &desc::config(self.class),
            (0x80, 6, 0x300, 0) => &[4, 3, 9, 4],
            (0x80, 0, 0, 0) | (0x81, 0, 0, 0..=2) | (0x82, 0, 0, 0 | 1 | 0x82) => &[0, 0],
            (2, 1, 0, 0 | 0x80 | 1 | 0x82) if len == 0 => &[],
            (0, 5, 0..=127, 0) if len == 0 => &[],
            (0, 9, 0..=1, 0) if len == 0 => {
                self.configure(val == 1)?;
                &[]
            }
            (0x80, 8, 0, 0) => &[self.configured as u8],
            (0x81, 10, 0, 0) if self.configured => &[0],
            (0x81, 10, 0, 1..=2) if self.configured => &[self.active[index as usize - 1] as u8],
            (1, 11, 0, 0) if self.configured && len == 0 => &[],
            (1, 11, 0..=1, 1..=2) if self.configured && len == 0 => {
                let i = index as usize - 1;
                self.streams[i].enable(val == 1)?;
                self.active[i] = val == 1;
                &[]
            }
            (0x21 | 0xa1, _, _, _) => return self.feature(s, data),
            _ => return Err(UsbError::Stall),
        };
        Ok(reply(data, len, response))
    }
    fn isoch(&mut self, ep: u8, data: &mut [u8]) -> UsbResult<usize> {
        let i = match ep {
            1 => 0,
            0x82 => 1,
            _ => return Err(UsbError::Stall),
        };
        if !self.active[i] {
            return Err(UsbError::Stall);
        }
        if data.len() > 192 || !data.len().is_multiple_of(4) {
            return Err(UsbError::Babble);
        }
        self.streams[i].enable(true)?;
        let Some(b) = self.streams[i].backend.as_ref() else {
            if i == 1 {
                data.fill(0)
            }
            return Ok(data.len());
        };
        let frames = if i == 0 {
            let mut scratch = [0; 192];
            let pcm = &mut scratch[..data.len()];
            pcm.copy_from_slice(data);
            self.gain(i, pcm);
            b.write_frames(pcm)
        } else {
            b.read_frames(data)
        }
        .map_err(|_| UsbError::Transaction)?;
        if frames > data.len() / 4 {
            return Err(UsbError::Babble);
        }
        let n = frames * 4;
        if i == 1 {
            self.gain(i, &mut data[..n]);
        }
        Ok(n)
    }
}
impl Wire for UsbAudioDevice {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> {
        (self.class == AudioClass::Uac2).put(out)?;
        self.configured.put(out)?;
        self.active.put(out)?;
        self.muted.put(out)?;
        self.volume.map(|v| v as u16).put(out)
    }
    fn get(input: &mut &[u8]) -> Result<Self> {
        let class = if bool::get(input)? {
            AudioClass::Uac2
        } else {
            AudioClass::Uac1
        };
        let configured = bool::get(input)?;
        let active = <[bool; 2]>::get(input)?;
        let muted = Wire::get(input)?;
        let volume = <[u16; 2]>::get(input)?.map(|v| v as i16);
        if (!configured && active.contains(&true))
            || volume.iter().any(|v| {
                !(class == AudioClass::Uac2 && *v == i16::MIN)
                    && (!(MIN..=0).contains(v) || v % STEP != 0)
            })
        {
            return Err(invalid());
        }
        Ok(Self {
            class,
            configured,
            active,
            muted,
            volume,
            ..Self::default()
        })
    }
}
