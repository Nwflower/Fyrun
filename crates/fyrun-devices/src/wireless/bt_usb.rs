use super::{
    BtBackend,
    bt_h4::{ACL, EVENT, H4, SCO, SIZES},
};
use crate::usb::{UsbDeviceBackend, UsbError, UsbResult, UsbSpeed};
use std::sync::{Arc, Mutex};

pub(super) struct State {
    pub h4: H4,
    pub frozen: bool,
}
pub struct UsbReimsBt {
    pub(super) backend: Arc<dyn BtBackend>,
    pub(super) state: Mutex<State>,
}
const DEVICE: [u8; 18] = [
    18, 1, 0, 2, 0xe0, 1, 1, 64, 0x5c, 0x0a, 0xe8, 0x21, 0x12, 1, 1, 2, 0, 1,
];
fn descriptor(value: u16) -> UsbResult<Vec<u8>> {
    match value {
        0x100 => Ok(DEVICE.to_vec()),
        0x200 => {
            let mut d = vec![
                9, 2, 177, 0, 2, 1, 0, 0xc0, 0, 9, 4, 0, 0, 3, 0xe0, 1, 1, 0, 7, 5, 0x81, 3, 16, 0,
                1, 7, 5, 0x82, 2, 64, 0, 0, 7, 5, 2, 2, 64, 0, 0,
            ];
            for (alt, size) in SIZES.into_iter().enumerate() {
                d.extend([9, 4, 1, alt as u8, 2, 0xe0, 1, 1, 0]);
                for ep in [0x83, 3] {
                    d.extend([7, 5, ep, 1, size as u8, 0, 1])
                }
            }
            Ok(d)
        }
        0x300 => Ok(vec![4, 3, 9, 4]),
        0x301 | 0x302 => {
            let name = if value == 0x301 {
                "reims-vgpu"
            } else {
                "Bluetooth Adapter"
            };
            let mut d = vec![(2 + name.len() * 2) as u8, 3];
            d.extend(name.encode_utf16().flat_map(u16::to_le_bytes));
            Ok(d)
        }
        _ => Err(UsbError::Stall),
    }
}
impl UsbReimsBt {
    pub fn new(backend: Arc<dyn BtBackend>) -> Self {
        Self {
            backend,
            state: Mutex::new(State {
                h4: H4::default(),
                frozen: false,
            }),
        }
    }
    fn active(&mut self) -> UsbResult<(&dyn BtBackend, &mut H4)> {
        let s = self.state.get_mut().map_err(|_| UsbError::Transaction)?;
        if s.frozen {
            return Err(UsbError::Nak);
        }
        Ok((self.backend.as_ref(), &mut s.h4))
    }
}
impl UsbDeviceBackend for UsbReimsBt {
    fn speed(&self) -> UsbSpeed {
        UsbSpeed::Full
    }
    fn hotplug(&mut self) -> UsbResult<()> {
        self.active().map(|_| ())
    }
    fn unplug(&mut self) -> UsbResult<()> {
        self.reset()
    }
    fn reset(&mut self) -> UsbResult<()> {
        let (b, h) = self.active()?;
        *h = H4::default();
        b.reset().map_err(|_| UsbError::Transaction)
    }
    fn cancel(&mut self, _ep: Option<u8>) -> UsbResult<()> {
        // All submitted transfers complete synchronously. xHCI retains NAKed TDs.
        Ok(())
    }
    fn control(&mut self, s: [u8; 8], data: &mut [u8]) -> UsbResult<usize> {
        let (b, h) = self.active()?;
        let value = u16::from_le_bytes([s[2], s[3]]);
        let index = u16::from_le_bytes([s[4], s[5]]);
        let length = u16::from_le_bytes([s[6], s[7]]) as usize;
        if s[0] & 128 == 0 && length != data.len() {
            return Err(UsbError::Stall);
        }
        let reply = match (s[0], s[1], value, index) {
            (0x20 | 0x21, 0 | 0xe0, _, _) if length >= 3 && length == 3 + data[2] as usize => {
                h.command(b, data)?;
                return Ok(length);
            }
            (0x80, 6, _, _) => descriptor(value)?,
            (0x80, 0, 0, 0) => vec![1, 0],
            (0x81, 0, 0, 0..=1) | (0x82, 0, 0, 0 | 0x81 | 2 | 0x82 | 3 | 0x83) => vec![0, 0],
            (2, 1, 0, 0x81 | 2 | 0x82 | 3 | 0x83) if length == 0 => return Ok(0),
            (0, 5, 0..=127, 0) if length == 0 => {
                h.address = value as u8;
                return Ok(0);
            }
            (0, 9, 0..=1, 0) if length == 0 => {
                h.config = value as u8;
                h.change_alt(0);
                return Ok(0);
            }
            (0x80, 8, 0, 0) => vec![h.config],
            (0x81, 10, 0, 0) => vec![0],
            (0x81, 10, 0, 1) => vec![h.alt],
            (1, 11, 0, 0) if length == 0 => return Ok(0),
            (1, 11, 0..=5, 1) if length == 0 => {
                if h.alt != value as u8 {
                    h.change_alt(value as u8)
                }
                return Ok(0);
            }
            _ => return Err(UsbError::Stall),
        };
        let n = length.min(data.len()).min(reply.len());
        data[..n].copy_from_slice(&reply[..n]);
        Ok(n)
    }
    fn bulk(&mut self, ep: u8, data: &mut [u8]) -> UsbResult<usize> {
        let (b, h) = self.active()?;
        match ep {
            2 => h.output(b, ACL, data),
            0x82 => h.receive(b, ACL, data),
            _ => Err(UsbError::Stall),
        }
    }
    fn interrupt(&mut self, ep: u8, data: &mut [u8]) -> UsbResult<usize> {
        let (b, h) = self.active()?;
        if ep != 0x81 {
            return Err(UsbError::Stall);
        }
        h.receive(b, EVENT, data)
    }
    fn isoch(&mut self, ep: u8, data: &mut [u8]) -> UsbResult<usize> {
        let (b, h) = self.active()?;
        match ep {
            3 => h.output(b, SCO, data),
            0x83 => h.receive(b, SCO, data),
            _ => Err(UsbError::Stall),
        }
    }
}
