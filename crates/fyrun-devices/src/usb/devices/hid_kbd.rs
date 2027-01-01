use super::{
    UsbError, UsbResult,
    hid::{Hid, hid_backend},
};

const DESCRIPTOR: &[u8] = &[
    5, 1, 9, 6, 0xa1, 1, 5, 7, 0x19, 0xe0, 0x29, 0xe7, 0x15, 0, 0x25, 1, 0x75, 1, 0x95, 8, 0x81, 2,
    0x95, 1, 0x75, 8, 0x81, 1, 0x95, 5, 0x75, 1, 5, 8, 0x19, 1, 0x29, 5, 0x91, 2, 0x95, 1, 0x75, 3,
    0x91, 1, 5, 7, 0x19, 0, 0x29, 0xdf, 0x15, 0, 0x26, 0xdf, 0, 0x95, 6, 0x75, 8, 0x81, 0, 0xc0,
];

pub struct UsbKeyboard {
    pub(in crate::usb) hid: Hid,
    pub(in crate::usb) leds: u8,
    pub(in crate::usb) protocol: u8,
    pub(in crate::usb) keys: [u8; 28],
    pub(in crate::usb) modifiers: u8,
}
impl Default for UsbKeyboard {
    fn default() -> Self {
        Self {
            hid: Hid::default(),
            leds: 0,
            protocol: 1,
            keys: [0; 28],
            modifiers: 0,
        }
    }
}
impl UsbKeyboard {
    pub fn leds(&self) -> u8 {
        self.leds
    }
    pub fn report(&self) -> [u8; 8] {
        let mut report = [0; 8];
        report[0] = self.modifiers;
        let mut index = 2;
        for key in 4..224 {
            if self.keys[key / 8] & (1 << (key % 8)) != 0 {
                if index == 8 {
                    report[2..].fill(1);
                    break;
                }
                report[index] = key as u8;
                index += 1;
            }
        }
        report
    }
    pub fn key(&mut self, usage: u8, pressed: bool) -> UsbResult<()> {
        let bits = match usage {
            4..=223 => &mut self.keys[(usage / 8) as usize],
            224..=231 => &mut self.modifiers,
            _ => return Err(UsbError::Stall),
        };
        let mask = 1 << (usage % 8);
        if (*bits & mask != 0) == pressed {
            return Ok(());
        }
        if self.hid.reports.len() >= 256 {
            if pressed {
                // Drop new presses when full without marking the key held.
                return Err(UsbError::Nak);
            }
            // Releases must never be lost or keys remain stuck in the guest.
            *bits &= !mask;
            let report = self.report();
            if let Some(last) = self.hid.reports.back_mut() {
                *last = report;
            } else {
                self.hid.reports.push_back(report);
            }
            return Ok(());
        }
        *bits ^= mask;
        self.hid.push(self.report())
    }
    pub(in crate::usb) fn advance(&mut self, frames: u32) {
        self.hid.advance(frames, self.report())
    }
    fn request(&mut self, s: [u8; 8], data: &mut [u8]) -> UsbResult<usize> {
        match s {
            [0x21, 9, 0, 2, 0, 0, 1, 0] if data.len() == 1 => {
                self.leds = data[0] & 31;
                Ok(1)
            }
            [0x21, 11, p @ 0..=1, 0, 0, 0, 0, 0] => {
                self.protocol = p;
                Ok(0)
            }
            [0xa1, 3, 0, 0, 0, 0, 1, 0] if !data.is_empty() => {
                data[0] = self.protocol;
                Ok(1)
            }
            _ => self.hid.request(s, data, DESCRIPTOR, &self.report()),
        }
    }
}
hid_backend!(UsbKeyboard, 8);
