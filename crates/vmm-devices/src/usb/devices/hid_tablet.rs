use super::{
    UsbError, UsbResult,
    hid::{Hid, hid_backend},
};

const DESCRIPTOR: &[u8] = &[
    5, 1, 9, 2, 0xa1, 1, 9, 1, 0xa1, 0, 5, 9, 0x19, 1, 0x29, 5, 0x15, 0, 0x25, 1, 0x75, 1, 0x95, 5,
    0x81, 2, 0x75, 3, 0x95, 1, 0x81, 1, 5, 1, 9, 0x30, 9, 0x31, 0x15, 0, 0x26, 0xff, 0x7f, 0x75,
    16, 0x95, 2, 0x81, 2, 9, 0x38, 0x15, 0x80, 0x25, 127, 0x75, 8, 0x95, 1, 0x81, 6, 0xc0, 0xc0,
];

#[derive(Default)]
pub struct UsbTablet {
    pub(in crate::usb) hid: Hid,
    pub(in crate::usb) position: [u8; 8],
}
impl UsbTablet {
    pub fn pointer(&mut self, buttons: u8, x: u16, y: u16, wheel: i8) -> UsbResult<()> {
        let [xl, xh] = x.min(32767).to_le_bytes();
        let [yl, yh] = y.min(32767).to_le_bytes();
        let report = [buttons & 31, xl, xh, yl, yh, wheel as u8, 0, 0];
        self.hid.push(report)?;
        self.position = report;
        self.position[5] = 0;
        Ok(())
    }
    pub(in crate::usb) fn advance(&mut self, frames: u32) {
        self.hid.advance(frames, self.position)
    }
    fn request(&mut self, s: [u8; 8], data: &mut [u8]) -> UsbResult<usize> {
        self.hid.request(s, data, DESCRIPTOR, &self.position[..6])
    }
}
hid_backend!(UsbTablet, 6);
