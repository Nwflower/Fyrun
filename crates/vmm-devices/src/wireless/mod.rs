//! RWLN v1 PCI transport and USB Bluetooth HCI. Host policy lives in injected backends.
pub mod awdl;
pub mod backend;
mod bt_h4;
mod bt_state;
mod bt_usb;
mod pci;
mod ring;
mod snapshot;
pub mod station;
pub mod wire;
mod wlan;
mod wlan_state;

pub use backend::{AwdlCapabilities, BtBackend, Side, WirelessState, WlanBackend};
pub use bt_usb::UsbReimsBt;
pub use pci::{BAR_SIZE, WlanPciConfig};
pub use ring::rwl_passed;
use vmm_contracts::VmmError;
pub use wlan::ReimsWlan;

type Result<T> = std::result::Result<T, VmmError>;
fn fault(why: &str) -> VmmError {
    VmmError::Device(format!("wireless: {why}"))
}
