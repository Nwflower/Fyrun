//! Versioned, length-delimited local RF protocol. Addresses use HCI wire order.
use crate::IpcStream;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

pub use fyrun_types::wireless::{
    Address, Advertising, Announcement, MAX_ACL, Queue, RSSI, Reception, Transmission,
};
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
