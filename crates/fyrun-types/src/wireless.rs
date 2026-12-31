//! Host/device radio messages. Addresses use HCI wire order.
//! IPC framing and worker lifetimes stay with the host.
use crate::VmmError;
use serde::{Deserialize, Serialize};
use std::time::Duration;
type Result<T> = std::result::Result<T, VmmError>;
pub type Address = [u8; 6];
pub const RSSI: i8 = -42;
pub const MAX_ACL: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Advertising {
    pub kind: u8,
    pub random: bool,
    pub address: Address,
    pub channels: u8,
    pub interval: u16,
    pub data: Vec<u8>,
}
impl Advertising {
    pub fn valid(&self) -> bool {
        self.kind <= 4
            && (1..=7).contains(&self.channels)
            && (32..=16384).contains(&self.interval)
            && self.data.len() <= 31
    }
}

#[derive(Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Announcement {
    pub mac: Address,
    /// Sixteen [channel, band, width LE16] windows.
    pub sequence: [[u8; 4]; 16],
    pub he: Option<Vec<u8>>,
    pub metric: u32,
}
impl Announcement {
    pub fn valid(&self) -> bool {
        self.he
            .as_ref()
            .is_none_or(|he| (21..=254).contains(&he.len()))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Transmission {
    Scan {
        enabled: bool,
        filter_duplicates: bool,
    },
    Advertise(Option<Advertising>),
    Connect(Address),
    Disconnect(u16),
    Reset,
    /// One complete H4 ACL packet, including PB/BC flags.
    Acl(Vec<u8>),
    Subscribe(bool),
    Announce(Announcement),
    Data(Vec<u8>),
    Action {
        to: Address,
        body: Vec<u8>,
    },
}
impl Transmission {
    pub fn valid(&self) -> bool {
        match self {
            Self::Advertise(Some(a)) => a.valid(),
            Self::Announce(a) => a.valid(),
            Self::Data(b) => (14..=1518).contains(&b.len()),
            Self::Action { body, .. } => body.len() <= 2304,
            Self::Acl(b) => valid_acl(b),
            Self::Disconnect(h) => (1..=0xeff).contains(h),
            _ => true,
        }
    }
}

fn valid_acl(b: &[u8]) -> bool {
    matches!(b, [2,_,_,lo,hi,data @ ..] if data.len() <= MAX_ACL && data.len() == u16::from_le_bytes([*lo,*hi]) as usize)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reception {
    H4(Vec<u8>),
    Peer(Announcement),
    Data(Vec<u8>),
    Action { from: Address, body: Vec<u8> },
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Queue {
    Bluetooth,
    Data,
    Management,
}
impl Reception {
    pub fn queue(&self) -> Queue {
        match self {
            Self::H4(_) => Queue::Bluetooth,
            Self::Data(_) => Queue::Data,
            _ => Queue::Management,
        }
    }
    pub fn valid(&self) -> bool {
        match self {
            Self::H4(b) => {
                valid_acl(b)
                    || matches!(b.as_slice(), [4,_,n,data @ ..] if *n as usize == data.len())
            }
            Self::Peer(a) => a.valid(),
            Self::Data(b) => (14..=1518).contains(&b.len()),
            Self::Action { body, .. } => body.len() <= 2304,
        }
    }
}

/// Optional host uplink for the station, independent of the local radio bus.
pub trait StationNetwork: Send + Sync {
    fn link_up(&self) -> bool;
    fn set_mac(&self, mac: Address) -> Result<()>;
    /// False indicates backpressure. No bytes are queued on failure.
    fn try_send_frame(&self, frame: &[u8]) -> Result<bool>;
    fn receive_frame(&self) -> Result<Option<Vec<u8>>>;
}

/// Nonblocking data path. Only quiescing a controller may wait for a flush.
pub trait RadioPeer: Send + Sync {
    type Station: StationNetwork;
    fn address(&self) -> Address;
    fn try_batch(&self, tx: Vec<Transmission>) -> Result<bool>;
    fn try_send(&self, tx: Transmission) -> Result<bool> {
        self.try_batch(vec![tx])
    }
    fn try_recv(&self, queue: Queue) -> Result<Option<Reception>>;
    fn connected_acl(&self) -> Result<bool>;
    fn flush(&self, timeout: Duration) -> Result<()>;
}
