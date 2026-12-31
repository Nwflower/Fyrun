//! RDBP v1 private-copy worker transport. No guest mapping enters this API.
mod artifact;
mod ring;
mod sha256;
mod worker;

use crate::SharedRegion;
pub use sha256::sha256_hex;
use std::io;
use vmm_contracts::{RdbpDescriptor, RdbpHandshake};
pub use worker::{ChannelState, Worker, WorkerEndpoint};

pub type Packet = (RdbpDescriptor, Vec<u8>);

fn invalid(reason: impl ToString) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.to_string())
}
