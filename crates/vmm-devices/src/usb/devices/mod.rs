//! Directly attached USB device implementations (HID, trackpad, UAC1/2).
mod hid;
mod hid_kbd;
mod hid_tablet;
mod trackpad;
mod uac;
mod uac_descriptors;

pub(in crate::usb) use hid::Hid;
pub use hid_kbd::UsbKeyboard;
pub use hid_tablet::UsbTablet;
pub use trackpad::{TouchContact, UsbTrackpad};
pub use uac::{AudioClass, UsbAudioDevice};

use super::{Result, UsbDeviceBackend, UsbError, UsbResult, UsbSpeed, backend, wire};
