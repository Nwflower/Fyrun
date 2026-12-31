use super::{UsbError, UsbResult};
use std::collections::VecDeque;

#[derive(Default)]
pub(in crate::usb) struct Hid {
    pub idle: u8,
    pub elapsed: u32,
    pub config: u8,
    pub reports: VecDeque<[u8; 8]>,
}
impl Hid {
    pub fn push(&mut self, report: [u8; 8]) -> UsbResult<()> {
        if self.reports.len() >= 256 {
            return Err(UsbError::Nak);
        }
        self.reports.push_back(report);
        Ok(())
    }
    pub fn advance(&mut self, frames: u32, report: [u8; 8]) {
        if self.idle != 0 && self.reports.is_empty() {
            self.elapsed = self.elapsed.saturating_add(frames);
            if self.elapsed >= u32::from(self.idle) * 32 {
                self.reports.push_back(report);
                self.elapsed = 0;
            }
        }
    }
    pub fn poll(&mut self, ep: u8, data: &mut [u8], size: usize) -> UsbResult<usize> {
        if ep != 0x81 {
            return Err(UsbError::Stall);
        }
        let report = self.reports.front().ok_or(UsbError::Nak)?;
        if data.len() < size {
            return Err(UsbError::Babble);
        }
        data[..size].copy_from_slice(&report[..size]);
        self.reports.pop_front();
        self.elapsed = 0;
        Ok(size)
    }
    pub fn request(
        &mut self,
        s: [u8; 8],
        data: &mut [u8],
        descriptor: &[u8],
        report: &[u8],
    ) -> UsbResult<usize> {
        let boot = u8::from(report.len() == 8);
        let hid = [9, 33, 0x11, 1, 0, 1, 34, descriptor.len() as u8, 0];
        let device = [
            18,
            1,
            0,
            2,
            0,
            0,
            0,
            64,
            0x36,
            0x1b,
            2 - boot,
            0,
            0,
            1,
            0,
            0,
            0,
            1,
        ];
        let mut config = [
            9, 2, 34, 0, 1, 1, 0, 0x80, 50, 9, 4, 0, 0, 1, 3, boot, boot, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 7, 5, 0x81, 3, 8, 0, 10,
        ];
        config[18..27].copy_from_slice(&hid);
        let response: &[u8] = match (s[0], s[1], u16::from_le_bytes([s[2], s[3]])) {
            (0x80, 6, 0x100) => &device,
            (0x80, 6, 0x200) => &config,
            (0x80, 6, 0x300) => &[4, 3, 9, 4],
            (0x81, 6, 0x2100) => &hid,
            (0x81, 6, 0x2200) => descriptor,
            (0x80..=0x82, 0, 0) => &[0, 0],
            (2, 1, 0) if s[4..] == [0x81, 0, 0, 0] => &[],
            (0, 5, 0..=127) => &[],
            (0, 9, v @ 0..=1) => {
                self.config = v as u8;
                &[]
            }
            (0x80, 8, 0) => std::slice::from_ref(&self.config),
            (0x81, 10, 0) => &[0],
            (1, 11, 0) => &[],
            (0xa1, 1, 0x100) => report,
            (0x21, 10, _) if s[2] == 0 => {
                self.idle = s[3];
                self.elapsed = 0;
                &[]
            }
            (0xa1, 2, 0) => std::slice::from_ref(&self.idle),
            _ => return Err(UsbError::Stall),
        };
        let n = data
            .len()
            .min(response.len())
            .min(u16::from_le_bytes([s[6], s[7]]) as usize);
        data[..n].copy_from_slice(&response[..n]);
        Ok(n)
    }
}

macro_rules! hid_backend {
    ($name:ident,$size:expr) => {
        impl super::UsbDeviceBackend for $name {
            fn speed(&self) -> super::UsbSpeed {
                super::UsbSpeed::Full
            }
            fn hotplug(&mut self) -> UsbResult<()> {
                Ok(())
            }
            fn unplug(&mut self) -> UsbResult<()> {
                self.reset()
            }
            fn cancel(&mut self, _endpoint: Option<u8>) -> UsbResult<()> {
                Ok(())
            }
            fn reset(&mut self) -> UsbResult<()> {
                *self = Self::default();
                Ok(())
            }
            fn control(&mut self, setup: [u8; 8], data: &mut [u8]) -> UsbResult<usize> {
                self.request(setup, data)
            }
            fn bulk(&mut self, _ep: u8, _data: &mut [u8]) -> UsbResult<usize> {
                Err(UsbError::Stall)
            }
            fn isoch(&mut self, _ep: u8, _data: &mut [u8]) -> UsbResult<usize> {
                Err(UsbError::Stall)
            }
            fn interrupt(&mut self, ep: u8, data: &mut [u8]) -> UsbResult<usize> {
                self.hid.poll(ep, data, $size)
            }
        }
    };
}
pub(super) use hid_backend;
