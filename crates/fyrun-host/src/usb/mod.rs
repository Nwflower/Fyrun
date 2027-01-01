//! Host-side USB passthrough and virtual USB-C data cable primitives (Layer 2).
pub mod cable;
mod passthrough_types;
#[cfg(target_os = "linux")]
pub mod usbfs;
#[cfg(windows)]
pub mod winusb;
#[cfg(windows)]
pub mod winusb_enum;
pub use cable::{VirtualUsbCableGadget, VirtualUsbCableHost};
pub use passthrough_types::*;

fn transfer_buffer(data: &mut [u8]) -> *mut u8 {
    if data.is_empty() {
        std::ptr::null_mut()
    } else {
        data.as_mut_ptr()
    }
}
