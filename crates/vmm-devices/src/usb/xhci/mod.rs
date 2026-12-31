//! xHCI 1.0 host controller core (registers, rings, TRBs, commands, events, transfers, vmstate).
mod cmd;
mod context;
mod controller;
mod event;
mod pci;
pub mod regs;
mod ring;
mod td;
mod transfer;
mod vmstate;

pub(in crate::usb) use context::{Endpoint, Slot};
pub(in crate::usb) use controller::Engine;
pub use controller::XhciController;
pub(in crate::usb) use event::{Interrupter, MAX_BACKLOG, MAX_SEGMENTS, Posted, Segment};
pub use pci::{XHCI_BAR0_SIZE, XhciPciConfig};
pub(in crate::usb) use regs::Registers;
pub(in crate::usb) use ring::Trb;

use super::{
    Result, TouchContact, UsbAudioDevice, UsbDeviceBackend, UsbError, UsbKeyboard, UsbTablet,
    UsbTrackpad, VmmError, backend, fault, wire,
};
