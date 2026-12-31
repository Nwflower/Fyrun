//! PCI BAR aperture validation against the MMIO window, bus snapshot, RAM, and sibling BARs.
use super::pcie::BarTarget;
use vmm_contracts::{Gpa, MemoryLayout, VmmError};

pub(crate) fn validate_targets(
    layout: &MemoryLayout,
    bus: &[(Gpa, u64)],
    host: &[(Gpa, u64)],
    targets: &[(u8, BarTarget)],
) -> Result<(), VmmError> {
    let mut windows: Vec<(Gpa, u64)> = Vec::new();
    for (_, target) in targets {
        let Some(base) = target.base else {
            continue;
        };
        let size = target.size;
        if size == 0
            || !size.is_power_of_two()
            || !base.0.is_multiple_of(size)
            || base.0.checked_add(size).is_none()
        {
            return Err(VmmError::Device(format!(
                "invalid PCI BAR{} aperture {:#x}/{:#x}",
                target.bar, base.0, size
            )));
        }
        let end = base.0 + size;
        let window_start = layout.pci_mmio32_base;
        let window_end = window_start + layout.pci_mmio32_size;
        if base.0 < window_start || end > window_end {
            return Err(VmmError::Device(format!(
                "PCI BAR{} {:#x} outside MMIO window",
                target.bar, base.0
            )));
        }
        if bus
            .iter()
            .any(|&(other, other_size)| other.0 < end && base.0 < other.0 + other_size)
        {
            return Err(VmmError::Device(format!(
                "PCI BAR{} {:#x} overlaps another MMIO region",
                target.bar, base.0
            )));
        }
        if host
            .iter()
            .any(|&(other, other_size)| other.0 < end && base.0 < other.0 + other_size)
        {
            return Err(VmmError::Device(format!(
                "PCI BAR{} {:#x} overlaps mapped guest memory",
                target.bar, base.0
            )));
        }
        if windows
            .iter()
            .any(|&(other, other_size)| other.0 < end && base.0 < other.0 + other_size)
        {
            return Err(VmmError::Device(format!(
                "PCI BAR{} {:#x} overlaps another BAR target",
                target.bar, base.0
            )));
        }
        windows.push((base, size));
    }
    Ok(())
}
