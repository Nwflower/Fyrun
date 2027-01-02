//! OS-agnostic virtual hardware devices:
//! PCIe ECAM, NVMe 1.4, VirtIO-PCI, xHCI + USB HID/passthrough, AppleSMC, SMBIOS, ACPI, WLAN/BT.

pub mod nvme;
pub mod pc;
pub mod usb;
pub mod virtio;
pub mod wireless;

/// Fixed PCI bus 0 device slots aligned with Q35/macOS expectations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PciSlot {
    HostBridge = 0x00,
    RootPort = 0x01,
    VirtioNet = 0x03,
    ReimsGraphics = 0x04,
    Xhci = 0x05,
    VirtioBlk = 0x06,
    VirtioSoundOut = 0x07,
    VirtioSoundIn = 0x08,
    VirtioGpu = 0x09,
    NvmeSystem = 0x0a,
    NvmeOpenCore = 0x0b,
    VirtioInputKeyboard = 0x0c,
    VirtioInputTablet = 0x0d,
    VirtioRng = 0x0e,
    VirtioBlk2 = 0x0f,
    VirtioBlk3 = 0x10,
    VirtioBlk4 = 0x11,
    VirtioVsock = 0x12,
    VirtioFs = 0x13,
    VirtioConsole = 0x14,
    NvmeExtra1 = 0x15,
    NvmeExtra2 = 0x16,
    NvmeExtra3 = 0x17,
    NvmeExtra4 = 0x18,
    Ich9Hda = 0x1b,
    ReimsWlan = 0x1c,
    Ich9Lpc = 0x1f,
}

impl PciSlot {
    pub const NVME_EXTRAS: [Self; 4] = [
        Self::NvmeExtra1,
        Self::NvmeExtra2,
        Self::NvmeExtra3,
        Self::NvmeExtra4,
    ];
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graphics_slot_matches_macos_contract() {
        assert_eq!(PciSlot::ReimsGraphics as u8, 0x04);
        assert_eq!(PciSlot::Xhci as u8, 0x05);
    }
}
