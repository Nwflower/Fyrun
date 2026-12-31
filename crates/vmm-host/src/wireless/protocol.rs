//! Versioned, length-delimited local RF protocol. Addresses use HCI wire order.
use crate::IpcStream;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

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
    pub(super) fn report(&self) -> Reception {
        let n = self.data.len() as u8;
        let mut bytes = vec![
            4,
            0x3e,
            12 + n,
            2,
            1,
            if self.kind == 4 { 1 } else { self.kind },
            self.random as u8,
        ];
        bytes.extend(self.address);
        bytes.push(n);
        bytes.extend(&self.data);
        bytes.push(RSSI as u8);
        Reception::H4(bytes)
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
    pub(super) fn valid(&self) -> bool {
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
#[derive(Serialize, Deserialize)]
pub(super) enum Request {
    HelloV1(Address),
    Poll(Option<Transmission>),
    Bye,
}
#[derive(Default, Serialize, Deserialize)]
pub(super) struct Reply {
    pub packet: Option<Reception>,
    pub dropped: u64,
    pub connected: bool,
}
const LIMIT: usize = 20 * 1024;
pub(super) fn send(stream: &mut IpcStream, value: &impl Serialize) -> io::Result<()> {
    let data = serde_json::to_vec(value)?;
    if data.len() > LIMIT {
        return Err(io::Error::other("oversized wireless message"));
    }
    stream.write_all(&(data.len() as u32).to_le_bytes())?;
    stream.write_all(&data)
}
pub(super) fn read<T: DeserializeOwned>(stream: &mut IpcStream) -> io::Result<T> {
    // Bound the entire frame, including a client trickling single bytes.
    let start = Instant::now();
    let mut fill = |mut data: &mut [u8]| -> io::Result<()> {
        while !data.is_empty() {
            let remaining = Duration::from_secs(2).saturating_sub(start.elapsed());
            if remaining.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            stream.set_read_timeout(Some(remaining))?;
            let count = stream.read(data)?;
            if count == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            data = &mut data[count..];
        }
        Ok(())
    };
    let mut size = [0; 4];
    fill(&mut size)?;
    let len = u32::from_le_bytes(size) as usize;
    if len > LIMIT {
        return Err(io::Error::other("oversized wireless message"));
    }
    let mut data = vec![0; len];
    fill(&mut data)?;
    Ok(serde_json::from_slice(&data)?)
}
