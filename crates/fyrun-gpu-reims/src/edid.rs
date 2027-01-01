//! Virtual digital panel. No host display query or native GPU ABI required.
use super::{MAX_DISPLAYS, error};
use fyrun_types::{DisplayMode, VmmError};

const BLOCK: usize = 128;
const HD: DisplayMode = DisplayMode {
    width: 1920,
    height: 1080,
    refresh_hz: 60,
};

/// Build the connector's EDID. Only an absent mode selects the headless default.
pub fn generate_edid(display: u32, mode: Option<DisplayMode>) -> Result<Vec<u8>, VmmError> {
    let mode = mode.unwrap_or(HD);
    if display >= MAX_DISPLAYS
        || !(640..=65535).contains(&mode.width)
        || !(480..=65535).contains(&mode.height)
        || !matches!(mode.refresh_hz, 60 | 120)
    {
        return Err(error("invalid EDID display or timing"));
    }
    let panel = Timing::new(mode).ok_or_else(|| error("invalid EDID display or timing"))?;
    let extended = !panel.fits_base();
    let cea = mode.width > HD.width || mode.height > HD.height;
    let mm = |pixels: u32| ((u64::from(pixels) * 254 + 1100) / 2200).min(4095) as u32;
    let size = [mm(mode.width), mm(mode.height)];
    let mut base = [0; BLOCK];
    base[..8].copy_from_slice(&[0, 255, 255, 255, 255, 255, 255, 0]);
    base[8..10].copy_from_slice(&0x49adu16.to_be_bytes()); // RMM
    base[10..12].copy_from_slice(&super::PCI_DEVICE_ID.to_le_bytes());
    base[12..16].copy_from_slice(&(display + 1).to_le_bytes());
    base[16..21].copy_from_slice(&[1, 36, 1, 4, 0xa5]); // 2026, EDID 1.4, 8-bit DP
    base[21..23].copy_from_slice(&size.map(|mm| ((mm + 5) / 10).min(255) as u8));
    base[23] = 120; // gamma 2.20
    base[24] = if extended { 0x04 } else { 0x06 }; // sRGB, native if first DTD
    base[25..35].copy_from_slice(&[0xee, 0x91, 0xa3, 0x54, 0x4c, 0x99, 0x26, 0x0f, 0x50, 0x54]);
    base[35] = 0x20; // Established 640x480 at 60 Hz
    base[38..54].fill(1); // unused standard timings

    let slower = Timing::new(DisplayMode {
        refresh_hz: 60,
        ..mode
    });
    let first = if !extended {
        panel
    } else if let Some(s) = slower.filter(|s| s.fits_base()) {
        s
    } else {
        Timing::new(DisplayMode {
            width: 2560,
            height: 1440,
            ..HD
        })
        .ok_or_else(|| error("invalid fallback EDID display or timing"))?
    };
    first.dtd(&mut base[54..72], size);
    if mode.refresh_hz == 120
        && !extended
        && let Some(s) = slower
    {
        s.dtd(&mut base[72..90], size);
    } else {
        base[75] = 0x10; // dummy descriptor
    }
    base[93] = 0xfc;
    base[95..108].copy_from_slice(b"Reims Display");
    base[111] = 0x10;
    base[126] = u8::from(cea);
    checksum(&mut base);

    let mut bytes = base.to_vec();
    if cea {
        bytes.extend_from_slice(&cta(panel));
    }
    Ok(bytes)
}

fn checksum(bytes: &mut [u8]) {
    let last = bytes.len() - 1;
    bytes[last] = bytes[..last]
        .iter()
        .fold(0u8, |sum, &v| sum.wrapping_sub(v));
}

fn cta(panel: Timing) -> [u8; BLOCK] {
    let mode = panel.mode;
    let mut block = [0; BLOCK];
    // Video data block in preference order. VIC 1 is VGA, 16 is 1080p60.
    let codes: &[u8] = match (mode.width, mode.height, mode.refresh_hz) {
        (3840, 2160, 120) => &[118, 97, 16, 1],
        (3840, 2160, 60) => &[97, 16, 1],
        (_, h, _) if h >= 1080 && mode.width >= 1920 => &[16, 1],
        _ => &[1],
    };
    let mut end = 5 + codes.len();
    block[..5].copy_from_slice(&[2, 3, 0, 0x80, 0x40 | codes.len() as u8]);
    block[5..end].copy_from_slice(codes);
    // RGB quantization selectable, no overscan. Explicit preference avoids
    // letting a compatibility VIC take precedence over the panel timing.
    block[end..end + 3].copy_from_slice(&[0xe2, 0, 0x4a]);
    end += 3;
    let preferred = if panel.fits_base() {
        129 // first base DTD
    } else if codes[0] == 118 {
        118 // UHD120 has a VIC, so CTA forbids duplicating it as Type VII
    } else {
        block[end..end + 3].copy_from_slice(&[0xf6, 0x22, 2]);
        panel.type_vii(&mut block[end + 3..end + 23]);
        end += 23;
        145 // first 20-byte DTD
    };
    block[end..end + 3].copy_from_slice(&[0xe2, 0x0d, preferred]);
    block[2] = (end + 3) as u8;
    checksum(&mut block);
    block
}

#[derive(Clone, Copy)]
struct Timing {
    mode: DisplayMode,
    clock: u32, // 10 kHz
    blank: [u32; 2],
    front: [u32; 2],
    sync: [u32; 2],
    polarity: u8,
}

impl Timing {
    // Inputs are bounded by generate_edid. Use a 460 us minimum vertical
    // blank for virtual reduced-blanking modes. Round the clock only once.
    fn new(mode: DisplayMode) -> Option<Self> {
        let DisplayMode {
            width,
            height,
            refresh_hz,
        } = mode;
        let (blank, front, sync, polarity) = match (width, height, refresh_hz) {
            (640, 480, 60) => ([160, 45], [16, 10], [96, 2], 0),
            (1920, 1080, _) => ([280, 45], [88, 4], [44, 5], 6),
            (3840, 2160, _) => ([560, 90], [176, 8], [88, 10], 6),
            _ => {
                let duty = 460 * u64::from(refresh_hz);
                let lines = (u64::from(height) * duty).div_ceil(1_000_000 - duty);
                let lines = u32::try_from(lines).ok()?;
                let vsync = if u64::from(width) * 10 == u64::from(height) * 16 {
                    6
                } else {
                    5
                };
                ([160, lines.max(15)], [48, 3], [32, vsync], 2)
            }
        };
        if blank[0] > 65535 || blank[1] > 65535 {
            return None;
        }
        let hz = u64::from(width + blank[0]) * u64::from(height + blank[1]) * u64::from(refresh_hz);
        let clock_10khz = if (width, height, refresh_hz) == (640, 480, 60) {
            2518u64
        } else {
            (hz + 5000) / 10000
        };
        // DisplayID Type VII encodes pixel clock - 1 in 24-bit kHz (<= 16,777,216 kHz).
        if clock_10khz == 0 || clock_10khz * 10 > (1u64 << 24) {
            return None;
        }
        let clock = u32::try_from(clock_10khz).ok()?;
        Some(Self {
            mode,
            clock,
            blank,
            front,
            sync,
            polarity,
        })
    }

    fn fits_base(self) -> bool {
        self.mode.width <= 4095 && self.mode.height <= 4095 && self.clock <= u16::MAX.into()
    }

    fn dtd(self, d: &mut [u8], [mm_x, mm_y]: [u32; 2]) {
        let pair = |x: u32, y: u32| [x as u8, y as u8, ((x >> 8) << 4 | (y >> 8)) as u8];
        d[..2].copy_from_slice(&(self.clock as u16).to_le_bytes());
        d[2..5].copy_from_slice(&pair(self.mode.width, self.blank[0]));
        d[5..8].copy_from_slice(&pair(self.mode.height, self.blank[1]));
        // Horizontal sync fields fit eight bits and vertical fields four.
        d[8] = self.front[0] as u8;
        d[9] = self.sync[0] as u8;
        d[10] = (self.front[1] << 4 | self.sync[1]) as u8;
        d[12..15].copy_from_slice(&pair(mm_x, mm_y));
        d[17] = 0x18 | self.polarity;
    }

    fn type_vii(self, d: &mut [u8]) {
        // CTA-861-I Table 108: kHz and each pixel/line field are biased by one.
        d[..3].copy_from_slice(&(self.clock * 10 - 1).to_le_bytes()[..3]);
        let DisplayMode { width, height, .. } = self.mode;
        d[3] = if width * 9 == height * 16 {
            4
        } else if width * 10 == height * 16 {
            5
        } else {
            8
        };
        for (i, active) in [width, height].into_iter().enumerate() {
            let fields = [active, self.blank[i], self.front[i], self.sync[i]];
            for (j, value) in fields.into_iter().enumerate() {
                let start = 4 + 8 * i + 2 * j;
                d[start..start + 2].copy_from_slice(&((value - 1) as u16).to_le_bytes());
            }
            if self.polarity & (2 << i) != 0 {
                d[9 + 8 * i] |= 0x80;
            }
        }
    }
}
