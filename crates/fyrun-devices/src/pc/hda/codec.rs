//! HD Audio 1.0a §7. One audio function group, one stereo DAC and one line-out pin.
//! The DAC volume range is -96..0 dB in 1 dB steps, with independent mute.
const AMP: u32 = 0x8003_6060;

#[derive(Default)]
pub(super) struct Codec {
    pub format: u16,
    pub stream: u8,
    pub pin: u8,
    pub gain: [u8; 2],
    pub power: u8,
}

fn parameter(node: u8, id: u8) -> u32 {
    match (node, id) {
        (0, 0) => 0x1af4_0001,
        (0, 2) => 0x0010_0001,
        (0, 4) => 0x0001_0001,
        (1, 4) => 0x0002_0002,
        (1, 5) => 1, // audio function
        (1, 8) => 0x0000_0808,
        (1 | 2, 10) => 0x0002_0060, // signed 16-bit, 44.1 and 48 kHz
        (1 | 2, 11) => 1,           // PCM
        (1, 15) => 0x09,            // D0 and D3
        (1 | 2, 18) => AMP,
        (2, 9) => 0x05,        // stereo, output amplifier
        (3, 9) => 0x0040_0101, // stereo pin, connection list
        (3, 12) => 0x10,       // output
        (3, 14) => 1,          // one short connection
        _ => 0,
    }
}

impl Codec {
    pub fn verb(&mut self, cmd: u32) -> u32 {
        let node = (cmd >> 20) as u8;
        let payload = cmd as u8;
        if cmd >> 28 != 0 {
            return 0;
        }
        match (node, (cmd >> 8) & 0xfff) {
            (_, 0xf00) => return parameter(node, payload),
            (1, 0x7ff) => *self = Self::default(),
            (1, 0x705) => self.power = payload & 3,
            (1, 0xf05) => return u32::from(self.power) * 0x11,
            (2, 0x200..=0x2ff) => self.format = cmd as u16,
            (2, 0xa00) => return self.format.into(),
            (2, 0x706) => self.stream = payload,
            (2, 0xf06) => return self.stream.into(),
            (2, 0x380..=0x3ff) => {
                if cmd & (1 << 13) != 0 {
                    self.gain[0] = payload;
                }
                if cmd & (1 << 12) != 0 {
                    self.gain[1] = payload;
                }
            }
            (2, 0xb00..=0xbff) => return self.gain[usize::from(cmd & (1 << 13) == 0)].into(),
            (3, 0xf02) if payload == 0 => return 2,
            (3, 0xf1c) => return 0x0101_4010, // rear green 1/8" jack, association 1
            (3, 0x707) => self.pin = payload & 0x40,
            (3, 0xf07) => return self.pin.into(),
            _ => {}
        }
        0
    }

    pub fn amplify(&self, tag: u8, format: u16, bytes: &mut [u8]) {
        if self.stream != tag << 4
            || tag == 0
            || self.pin == 0
            || self.power != 0
            || self.format != format
        {
            bytes.fill(0);
            return;
        }
        let scale = self.gain.map(|g| {
            if g & 0x80 != 0 {
                0.0
            } else {
                10.0_f32.powf((f32::from(g.min(96)) - 96.0) / 20.0)
            }
        });
        for (i, s) in bytes.chunks_exact_mut(2).enumerate() {
            let x = i16::from_le_bytes([s[0], s[1]]);
            let channel = i & usize::from(format & 1);
            s.copy_from_slice(&((f32::from(x) * scale[channel]).round() as i16).to_le_bytes());
        }
    }
}
