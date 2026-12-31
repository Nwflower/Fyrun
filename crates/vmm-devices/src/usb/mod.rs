//! OS-independent xHCI 1.0 host controller and directly attached USB devices.
#![deny(unsafe_code)]
mod backend;
mod devices;
mod wire;
mod xhci;

pub use backend::{UsbDeviceBackend, UsbError, UsbResult, UsbSpeed};
pub use devices::{AudioClass, TouchContact, UsbAudioDevice, UsbKeyboard, UsbTablet, UsbTrackpad};
pub use xhci::{XHCI_BAR0_SIZE, XhciController, XhciPciConfig, regs};

use vmm_contracts::VmmError;
type Result<T> = std::result::Result<T, VmmError>;
fn fault(reason: &str) -> VmmError {
    VmmError::Device(format!("xHCI: {reason}"))
}
