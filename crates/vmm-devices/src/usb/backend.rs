use super::{UsbKeyboard, UsbTablet};

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum UsbSpeed {
    Full = 1,
    Low = 2,
    High = 3,
    Super = 4,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum UsbError {
    Nak,
    Stall,
    Babble,
    Transaction,
}
pub type UsbResult<T> = std::result::Result<T, UsbError>;

pub(super) fn reply(data: &mut [u8], requested: usize, bytes: &[u8]) -> usize {
    let n = data.len().min(requested).min(bytes.len());
    data[..n].copy_from_slice(&bytes[..n]);
    n
}

/// Host adapters must return promptly. Nak defers work until wake or a clock tick.
/// The controller reuses the data slice after each callback.
/// IN writes into data, OUT reads it. Return the number of bytes transferred.
/// Endpoint addresses include the USB direction bit. Cancel(None) drains all endpoints.
pub trait UsbDeviceBackend: Send + Sync {
    fn speed(&self) -> UsbSpeed;
    fn hotplug(&mut self) -> UsbResult<()>;
    fn unplug(&mut self) -> UsbResult<()>;
    fn reset(&mut self) -> UsbResult<()>;
    fn cancel(&mut self, endpoint: Option<u8>) -> UsbResult<()>;
    fn control(&mut self, setup: [u8; 8], data: &mut [u8]) -> UsbResult<usize>;
    fn bulk(&mut self, ep: u8, data: &mut [u8]) -> UsbResult<usize>;
    fn interrupt(&mut self, ep: u8, data: &mut [u8]) -> UsbResult<usize>;
    fn isoch(&mut self, ep: u8, data: &mut [u8]) -> UsbResult<usize>;
}

pub(super) enum Device {
    Keyboard(UsbKeyboard),
    Tablet(UsbTablet),
    Audio(super::UsbAudioDevice),
    Trackpad(super::UsbTrackpad),
    Bluetooth(crate::wireless::UsbReimsBt),
    Host(Box<dyn UsbDeviceBackend>),
}
impl Device {
    pub fn advance(&mut self, frames: u32) {
        match self {
            Self::Keyboard(k) => k.advance(frames),
            Self::Tablet(t) => t.advance(frames),
            Self::Trackpad(t) => t.advance(frames),
            Self::Host(_) | Self::Bluetooth(_) | Self::Audio(_) => {}
        }
    }
    pub fn backend(&mut self) -> &mut dyn UsbDeviceBackend {
        match self {
            Self::Keyboard(d) => d,
            Self::Tablet(d) => d,
            Self::Audio(d) => d,
            Self::Trackpad(d) => d,
            Self::Bluetooth(d) => d,
            Self::Host(d) => d.as_mut(),
        }
    }
}
pub(super) fn address(dci: u8) -> u8 {
    if dci == 1 {
        0
    } else {
        (dci >> 1) | ((dci & 1) << 7)
    }
}
