//! Lock-free device bus, PCI addressing, and interrupt sink contracts (`contracts-v1.1`).
//!
//! All hot-path handlers take `&self` and require `Send + Sync`, enforcing the P006 anti-BQL
//! invariant across concurrent vCPU threads.

use serde::{Deserialize, Serialize};

use crate::{MsiMessage, VmmError};

/// Explicit outcome of a bus MMIO or I/O port dispatch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BusAccessResult {
    Handled,
    Unmapped,
    Fault,
}

/// Concurrent MMIO handler registered in the immutable-snapshot GPA routing table.
pub trait MmioHandler: Send + Sync {
    fn mmio_read(&self, offset: u64, data: &mut [u8]) -> BusAccessResult;
    fn mmio_write(&self, offset: u64, data: &[u8]) -> BusAccessResult;
}

/// Concurrent x86 I/O port handler registered in the immutable-snapshot port routing table.
pub trait IoPortHandler: Send + Sync {
    fn io_read(&self, offset: u16, data: &mut [u8]) -> BusAccessResult;
    fn io_write(&self, offset: u16, data: &[u8]) -> BusAccessResult;
}

/// Lock-free interrupt delivery target bridging devices to IOAPIC/GICv3 and direct MSI-X.
pub trait IrqSink: Send + Sync {
    fn set_gsi_level(&self, gsi: u32, high: bool) -> Result<(), VmmError>;
    fn signal_msi(&self, msg: MsiMessage) -> Result<(), VmmError>;
}

/// PCI Bus/Device/Function tuple.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PciAddress {
    pub bus: u8,
    pub device: u8,
    pub function: u8,
}

impl PciAddress {
    pub const fn new(bus: u8, device: u8, function: u8) -> Result<Self, VmmError> {
        if device >= 32 || function >= 8 {
            return Err(VmmError::Unsupported("invalid PCI device/function index"));
        }
        Ok(Self {
            bus,
            device,
            function,
        })
    }

    pub const fn ecam_offset(self, reg_offset: u16) -> u64 {
        ((self.bus as u64) << 20)
            | ((self.device as u64) << 15)
            | ((self.function as u64) << 12)
            | ((reg_offset as u64) & 0x0FFF)
    }
}

/// PCI Base Address Register aperture type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PciBarKind {
    Memory32,
    Memory64Prefetchable,
    Io,
}

/// Declarative PCI BAR allocation request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PciBarSpec {
    pub bar_index: u8,
    pub kind: PciBarKind,
    pub size: u64,
}

impl PciBarSpec {
    pub fn validate(&self) -> Result<(), VmmError> {
        if self.bar_index > 5 {
            return Err(VmmError::InvalidConfig(format!(
                "PCI BAR index {} out of range 0..=5",
                self.bar_index
            )));
        }
        if self.size == 0 || !self.size.is_power_of_two() {
            return Err(VmmError::InvalidConfig(format!(
                "PCI BAR{} size {} must be a non-zero power of two",
                self.bar_index, self.size
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pci_ecam_offset_and_bar_validation() {
        let addr = PciAddress::new(0, 4, 0).expect("valid BDF");
        assert_eq!(addr.ecam_offset(0x10), (4u64 << 15) | 0x10);
        assert!(PciAddress::new(0, 32, 0).is_err());

        let bar = PciBarSpec {
            bar_index: 2,
            kind: PciBarKind::Memory64Prefetchable,
            size: 1024 * 1024 * 1024,
        };
        assert!(bar.validate().is_ok());
    }
}
