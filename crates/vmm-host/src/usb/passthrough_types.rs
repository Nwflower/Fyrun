use std::{fmt, io};

pub const MAX_USB_TRANSFER: usize = 1 << 20;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum HostUsbSpeed {
    Full = 1,
    Low = 2,
    High = 3,
    Super = 4,
}

#[derive(Debug, PartialEq, Eq)]
pub enum HostUsbError {
    Nak,
    Stall,
    Babble,
    Transaction,
    Disconnected,
    Protocol,
    Host(String),
}
pub type HostUsbResult<T> = Result<T, HostUsbError>;
impl fmt::Display for HostUsbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "USB {self:?}")
    }
}
impl std::error::Error for HostUsbError {}
impl From<io::Error> for HostUsbError {
    fn from(e: io::Error) -> Self {
        match e.kind() {
            io::ErrorKind::UnexpectedEof
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::BrokenPipe => Self::Disconnected,
            _ => Self::Host(e.to_string()),
        }
    }
}
impl From<vmm_contracts::VmmError> for HostUsbError {
    fn from(e: vmm_contracts::VmmError) -> Self {
        Self::Host(e.to_string())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostUsbTransfer {
    Control([u8; 8]),
    Bulk(u8),
    Interrupt(u8),
    Isoch(u8),
}
impl HostUsbTransfer {
    pub fn endpoint(self) -> u8 {
        match self {
            Self::Control(_) => 0,
            Self::Bulk(e) | Self::Interrupt(e) | Self::Isoch(e) => e,
        }
    }
    pub fn input(self) -> bool {
        match self {
            Self::Control(s) => s[0] & 128 != 0,
            _ => self.endpoint() & 128 != 0,
        }
    }
    pub(super) fn check(self, len: usize) -> HostUsbResult<()> {
        if len > MAX_USB_TRANSFER {
            return Err(HostUsbError::Babble);
        }
        match self {
            Self::Control(s) if usize::from(u16::from_le_bytes([s[6], s[7]])) != len => {
                Err(HostUsbError::Stall)
            }
            Self::Control(_) => Ok(()),
            _ if !matches!(self.endpoint(),1..=15|129..=143) => Err(HostUsbError::Stall),
            _ => Ok(()),
        }
    }
}
/// IN fills the caller's slice, OUT consumes it. A NAK means retry the same
/// TD later. Endpoint numbers include direction; None cancels all pipes.
pub trait HostUsbTransport: Send + Sync {
    fn speed(&self) -> HostUsbSpeed;
    fn hotplug(&mut self) -> HostUsbResult<()>;
    fn unplug(&mut self) -> HostUsbResult<()>;
    fn reset(&mut self) -> HostUsbResult<()>;
    fn cancel(&mut self, ep: Option<u8>) -> HostUsbResult<()>;
    fn transfer(&mut self, request: HostUsbTransfer, data: &mut [u8]) -> HostUsbResult<usize>;
    fn control(&mut self, s: [u8; 8], data: &mut [u8]) -> HostUsbResult<usize> {
        self.transfer(HostUsbTransfer::Control(s), data)
    }
    fn bulk(&mut self, ep: u8, data: &mut [u8]) -> HostUsbResult<usize> {
        self.transfer(HostUsbTransfer::Bulk(ep), data)
    }
    fn interrupt(&mut self, ep: u8, data: &mut [u8]) -> HostUsbResult<usize> {
        self.transfer(HostUsbTransfer::Interrupt(ep), data)
    }
    fn isoch(&mut self, ep: u8, data: &mut [u8]) -> HostUsbResult<usize> {
        self.transfer(HostUsbTransfer::Isoch(ep), data)
    }
}
