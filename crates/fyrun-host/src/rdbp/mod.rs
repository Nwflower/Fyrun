//! RDBP v1 private-copy worker transport. No guest mapping enters this API.
mod artifact;
mod ring;
mod sha256;
mod worker;

use crate::SharedRegion;
use fyrun_types::{RdbpDescriptor, RdbpHandshake};
pub use sha256::{sha256_bytes_hex, sha256_hex};
use std::io;
pub use worker::{ChannelState, Worker, WorkerEndpoint};

pub type Packet = (RdbpDescriptor, Vec<u8>);

fn invalid(reason: impl ToString) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.to_string())
}
