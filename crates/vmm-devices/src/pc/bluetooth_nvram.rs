//! Binary defaults for the firmware variable store. No host NVRAM access.
pub const APPLE_GUID: &str = "7C436110-AB2A-4BBB-A880-FE41995C9F82";

/// Controller info must remain exactly 14 bytes, including all trailing zeros.
pub const DEFAULTS: [(&str, &[u8]); 2] = [
    ("bluetoothExternalDongleFailed", &[0]),
    ("bluetoothInternalControllerInfo", &[0; 14]),
];
