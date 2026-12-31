//! Host control server, snapshot coordination, and display capture helpers.
pub(crate) mod display;
pub(crate) mod handler;
pub(crate) mod server;
pub(crate) mod snapshot;

pub use handler::MachineControlHandle;
pub use server::ControlServer;
