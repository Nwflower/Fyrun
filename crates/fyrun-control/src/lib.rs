//! JSON-lines protocol, per-connection sessions and optional host transports.
#![forbid(unsafe_code)]

pub mod protocol;
#[cfg(feature = "server")]
pub mod server;
pub mod session;
