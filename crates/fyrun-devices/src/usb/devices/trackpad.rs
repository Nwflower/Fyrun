//! Parallel HID digitizer reports. Every occupied slot includes its own tip
//! state so a lift can retain the previous contact identifier and coordinates.
use super::{
    Result, UsbDeviceBackend, UsbError, UsbResult, UsbSpeed,
    backend::reply,
    wire::{Wire, invalid},
};
use std::collections::VecDeque;

const LIMIT: usize = 128;
const SIZE: usize = 35;
type Report = [u8; SIZE];
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TouchContact {
    pub id: u8,
    pub tip: bool,
    pub confidence: bool,
    pub x: u16,
    pub y: u16,
}

fn descriptor() -> Vec<u8> {
    let mut d = vec![5, 13, 9, 5, 0xa1, 1, 0x85, 1];
    for _ in 0..5 {
        // Finger, tip, confidence, six padding bits, identifier.
        d.extend([
            9, 0x22, 0xa1, 2, 9, 0x42, 9, 0x47, 0x15, 0, 0x25, 1, 0x75, 1, 0x95, 2, 0x81, 2, 0x75,
            6, 0x95, 1, 0x81, 3, 9, 0x51, 0x26, 255, 0, 0x75, 8, 0x81, 2,
        ]);
        // X and Y in 0.01 cm, physical extent 120 x 75 mm. Restore globals.
        d.extend([
            0xa4, 5, 1, 0x26, 255, 127, 0x75, 16, 0x55, 14, 0x65, 0x11, 0x35, 0, 9, 0x30, 0x46,
            0xb0, 4, 0x81, 2, 9, 0x31, 0x46, 0xee, 2, 0x81, 2, 0xb4, 0xc0,
        ]);
    }
    // Count, scan time (seconds x 10^-4), integrated click and padding.
    // Encode both maxima as signed +65535 without changing the 16-bit field.
    d.extend([
        9, 0x54, 0x25, 5, 0x81, 2, 0xa4, 9, 0x56, 0x27, 255, 255, 0, 0, 0x47, 255, 255, 0, 0, 0x55,
        12, 0x66, 1, 0x10, 0x75, 16, 0x81, 2, 0xb4, 5, 9, 9, 1, 0x25, 1, 0x75, 1, 0x81, 2, 0x75, 7,
        0x81, 3,
    ]);
    // Device capabilities: maximum contact count and button type.
    d.extend([
        5, 13, 0x85, 2, 9, 0x55, 0x25, 5, 0x75, 4, 0xb1, 2, 9, 0x59, 0x25, 2, 0xb1, 2, 0xc0,
    ]);
    // Digitizers / Device Configuration. Use one byte per feature
    // report in addition to its report ID.
    d.extend([5, 13, 9, 14, 0xa1, 1, 0x75, 8, 0x95, 1, 0x15, 0]);
    for (id, max) in [(0x52, 3), (0x57, 1), (0x58, 1)] {
        d.extend([0x85, id, 9, id, 0x25, max, 0xb1, 2]);
    }
    d.push(0xc0);
    // Input mode zero uses a relative mouse collection (report 3).
    d.extend([
        5, 1, 9, 2, 0xa1, 1, 0x85, 3, 9, 1, 0xa1, 0, 5, 9, 9, 1, 0x15, 0, 0x25, 1, 0x75, 1, 0x95,
        1, 0x81, 2, 0x75, 7, 0x81, 3, 5, 1, 9, 0x30, 9, 0x31, 0x15, 0x81, 0x25, 127, 0x75, 8, 0x95,
        2, 0x81, 6, 0xc0, 0xc0,
    ]);
    d
}

pub struct UsbTrackpad {
    apple: bool,
    input_mode: u8,
    surface: bool,
    button: bool,
    config: bool,
    idle: u8,
    elapsed: u32,
    // Remainder in 25 us units plus unreported time, modulo one wrap.
    ticks: u32,
    last: Report,
    reports: VecDeque<Report>,
}
impl Default for UsbTrackpad {
    fn default() -> Self {
        let mut last = [0; SIZE];
        last[0] = 1;
        Self {
            apple: false,
            input_mode: 3,
            surface: true,
            button: true,
            config: false,
            idle: 0,
            elapsed: 0,
            ticks: 0,
            last,
            reports: VecDeque::new(),
        }
    }
}
fn valid(report: &Report) -> bool {
    if report[0] == 3 {
        // The mouse sends only its four-byte prefix. The first finger's
        // absolute sample is private state for the next relative delta.
        return report[1] <= 1
            && !report[2..4].contains(&128)
            && report[4] <= 1
            && report[7] <= 127
            && report[9] <= 127
            && report[10..32] == [0; 22]
            && report[34] == 0;
    }
    let mut seen = [false; 256];
    if report[0] != 1 || report[31] > 5 || report[34] > 1 {
        return false;
    }
    for (i, c) in report[1..31].as_chunks::<6>().0.iter().enumerate() {
        if i >= report[31] as usize {
            if *c != [0; 6] {
                return false;
            }
        } else if c[0] > 3
            || c[3] > 127
            || c[5] > 127
            || std::mem::replace(&mut seen[c[1] as usize], true)
        {
            return false;
        }
    }
    true
}
impl UsbTrackpad {
    /// Identity-only profile. Input remains the parallel HID digitizer format.
    pub fn apple_mt2() -> Self {
        Self {
            apple: true,
            ..Self::default()
        }
    }
    pub fn is_apple(&self) -> bool {
        self.apple
    }
    pub fn report(&self) -> Report {
        self.last
    }
    pub fn touch(&mut self, contacts: &[TouchContact], click: bool) -> UsbResult<()> {
        if contacts.len() > 5 {
            return Err(UsbError::Stall);
        }
        if self.reports.len() >= LIMIT {
            return Err(UsbError::Nak);
        }
        let mut report = [0; SIZE];
        report[0] = 1;
        report[31] = contacts.len() as u8;
        report[34] = click as u8;
        for (c, bytes) in contacts.iter().zip(report[1..31].as_chunks_mut::<6>().0) {
            bytes[0] = c.tip as u8 | ((c.confidence as u8) << 1);
            bytes[1] = c.id;
            bytes[2..4].copy_from_slice(&c.x.to_le_bytes());
            bytes[4..6].copy_from_slice(&c.y.to_le_bytes());
        }
        if !valid(&report) {
            return Err(UsbError::Stall);
        }
        if !self.surface {
            report[1..32].fill(0);
        }
        if !self.button {
            report[34] = 0;
        }
        if !self.surface && !self.button {
            return Ok(());
        }
        if self.input_mode == 0 {
            let mut mouse = [0; SIZE];
            mouse[0] = 3;
            mouse[1] = report[34];
            if report[1] & 1 != 0 {
                mouse[4] = 1;
                mouse[5..10].copy_from_slice(&report[2..7]);
                if self.last[0] == 3 && self.last[4] == 1 && self.last[5] == mouse[5] {
                    for (delta, axis) in [(2, 6), (3, 8)] {
                        let old = i16::from_le_bytes([self.last[axis], self.last[axis + 1]]);
                        let new = i16::from_le_bytes([mouse[axis], mouse[axis + 1]]);
                        mouse[delta] = (new - old).clamp(-127, 127) as i8 as u8;
                    }
                }
            }
            report = mouse;
        }
        self.queue(report);
        Ok(())
    }
    fn queue(&mut self, mut report: Report) {
        let prev = u16::from_le_bytes([self.last[32], self.last[33]]);
        let time = prev.wrapping_add((self.ticks / 4).max(1) as u16);
        self.ticks %= 4;
        report[32..34].copy_from_slice(&time.to_le_bytes());
        self.reports.push_back(report);
        self.last = report;
        self.elapsed = 0;
    }
    pub fn advance(&mut self, microframes: u32) {
        self.ticks = self.ticks.wrapping_add(microframes.wrapping_mul(5)) % (4 * 65536);
        if self.idle != 0 && self.reports.is_empty() && (self.surface || self.button) {
            self.elapsed = self.elapsed.saturating_add(microframes);
            if self.elapsed >= u32::from(self.idle) * 32 {
                let mut idle = self.last;
                if idle[0] == 3 {
                    idle[2..4].fill(0);
                }
                self.queue(idle);
            }
        }
    }
}
impl UsbDeviceBackend for UsbTrackpad {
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
        *self = Self {
            apple: self.apple,
            ..Self::default()
        };
        Ok(())
    }
    fn bulk(&mut self, _: u8, _: &mut [u8]) -> UsbResult<usize> {
        Err(UsbError::Stall)
    }
    fn isoch(&mut self, _: u8, _: &mut [u8]) -> UsbResult<usize> {
        Err(UsbError::Stall)
    }
    fn interrupt(&mut self, ep: u8, data: &mut [u8]) -> UsbResult<usize> {
        if ep != 0x81 || !self.config {
            return Err(UsbError::Stall);
        }
        let report = self.reports.front().ok_or(UsbError::Nak)?;
        let size = if report[0] == 3 { 4 } else { SIZE };
        if data.len() < size {
            return Err(UsbError::Babble);
        }
        data[..size].copy_from_slice(&report[..size]);
        self.reports.pop_front();
        self.elapsed = 0;
        Ok(size)
    }
    fn control(&mut self, s: [u8; 8], data: &mut [u8]) -> UsbResult<usize> {
        let len = u16::from_le_bytes([s[6], s[7]]) as usize;
        let value = u16::from_le_bytes([s[2], s[3]]);
        let index = u16::from_le_bytes([s[4], s[5]]);
        let desc = descriptor();
        let [lo, hi] = (desc.len() as u16).to_le_bytes();
        let hid = [9, 33, 0x11, 1, 0, 1, 34, lo, hi];
        let mut config = [
            9, 2, 34, 0, 1, 1, 0, 0x80, 50, 9, 4, 0, 0, 1, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            7, 5, 0x81, 3, 64, 0, 1,
        ];
        config[18..27].copy_from_slice(&hid);
        let response: &[u8] = match (s[0], s[1], value, index) {
            (0x80, 6, 0x100, 0) if self.apple => {
                &[18, 1, 0, 2, 0, 0, 0, 64, 0xac, 5, 0x65, 2, 0, 1, 0, 0, 0, 1]
            }
            (0x80, 6, 0x100, 0) => &[
                18, 1, 0, 2, 0, 0, 0, 64, 0x36, 0x1b, 0x42, 0, 0, 1, 0, 0, 0, 1,
            ],
            (0x80, 6, 0x200, 0) => &config,
            (0x80, 6, 0x300, 0) => &[4, 3, 9, 4],
            (0x81, 6, 0x2100, 0) => &hid,
            (0x81, 6, 0x2200, 0) => &desc,
            (0x80 | 0x81, 0, 0, 0) | (0x82, 0, 0, 0 | 0x81) => &[0, 0],
            (2, 1, 0, 0x81) | (0, 5, 0..=127, 0) if len == 0 => &[],
            (0, 9, 0..=1, 0) if len == 0 => {
                self.config = value == 1;
                &[]
            }
            (0x80, 8, 0, 0) => &[self.config as u8],
            (0x81, 10, 0, 0) => &[0],
            (1, 11, 0, 0) if len == 0 => &[],
            (0xa1, 1, 0x103, 0) if self.last[0] == 3 => &self.last[..4],
            (0xa1, 1, 0x101, 0) if self.last[0] == 1 => &self.last,
            (0xa1, 1, 0x302, 0) => &[2, 5],
            (0xa1, 1, 0x352, 0) => &[0x52, self.input_mode],
            (0xa1, 1, 0x357, 0) => &[0x57, self.surface.into()],
            (0xa1, 1, 0x358, 0) => &[0x58, self.button.into()],
            (0x21, 9, 0x352 | 0x357 | 0x358, 0) => {
                let value = match data.get(..len) {
                    Some([id, v]) if *id == s[2] => *v,
                    Some([v]) => *v,
                    _ => return Err(UsbError::Stall),
                };
                let old = (self.input_mode, self.surface, self.button);
                match (s[2], value) {
                    (0x52, _) => self.input_mode = if value == 3 { 3 } else { 0 },
                    (0x57, 0 | 1) => self.surface = value != 0,
                    (0x58, 0 | 1) => self.button = value != 0,
                    _ => return Err(UsbError::Stall),
                }
                if old != (self.input_mode, self.surface, self.button) {
                    self.reports.clear();
                    self.elapsed = 0;
                    self.last = [0; SIZE];
                    self.last[0] = if self.input_mode == 3 { 1 } else { 3 };
                }
                return Ok(len);
            }
            (0xa1, 2, 0..=1, 0) => &[self.idle],
            (0x21, 10, _, 0) if len == 0 && s[2] <= 1 => {
                self.idle = s[3];
                self.elapsed = 0;
                &[]
            }
            (0xa1, 3, 0, 0) => &[1],
            (0x21, 11, 1, 0) if len == 0 => &[],
            _ => return Err(UsbError::Stall),
        };
        Ok(reply(data, len, response))
    }
}
impl Wire for UsbTrackpad {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> {
        // Keep the default v1 wire byte unchanged.
        let config = u8::from(self.config)
            | (u8::from(self.apple) << 1)
            | ((3 - self.input_mode) << 2)
            | (u8::from(!self.surface) << 4)
            | (u8::from(!self.button) << 5);
        config.put(out)?;
        self.idle.put(out)?;
        self.elapsed.put(out)?;
        self.ticks.put(out)?;
        self.last.put(out)?;
        self.reports.put(out)
    }
    fn get(input: &mut &[u8]) -> Result<Self> {
        let flags = u8::get(input)?;
        if flags > 63 || !matches!(flags & 12, 0 | 12) {
            return Err(invalid());
        }
        let idle = u8::get(input)?;
        let elapsed = u32::get(input)?;
        let ticks = u32::get(input)?;
        let last = Report::get(input)?;
        let count = u16::get(input)? as usize;
        if count > LIMIT
            || ticks >= 4 * 65536
            || !valid(&last)
            || (last[0] == 3) != (flags & 12 == 12)
            || (elapsed != 0 && (count != 0 || elapsed >= u32::from(idle) * 32))
        {
            return Err(invalid());
        }
        let mut reports = VecDeque::<Report>::with_capacity(count);
        for _ in 0..count {
            let r = Report::get(input)?;
            if !valid(&r)
                || r[0] != last[0]
                || reports.back().is_some_and(|p| p[32..34] == r[32..34])
            {
                return Err(invalid());
            }
            reports.push_back(r);
        }
        if reports.back().is_some_and(|r| *r != last) {
            return Err(invalid());
        }
        Ok(Self {
            config: flags & 1 != 0,
            apple: flags & 2 != 0,
            input_mode: 3 - ((flags >> 2) & 3),
            surface: flags & 16 == 0,
            button: flags & 32 == 0,
            idle,
            elapsed,
            ticks,
            last,
            reports,
        })
    }
}
