//! One target address space per restore, independent of current decode windows.
use crate::{Result, Topology, lock, vmstate::state};
use std::sync::Mutex;
use vmm_contracts::{AddressRange, AddressRangeKind};

pub struct BarPreflight {
    windows: Vec<AddressRange>,
    spans: Mutex<Vec<(u64, u64, String)>>,
}
impl BarPreflight {
    pub(crate) fn new(topology: &Topology) -> Self {
        Self {
            windows: topology
                .plan()
                .ranges
                .iter()
                .filter(|r| {
                    matches!(
                        r.kind,
                        AddressRangeKind::PciMmio32 | AddressRangeKind::PciMmio64
                    )
                })
                .copied()
                .collect(),
            spans: Mutex::default(),
        }
    }
    /// Register one enabled BAR during detached load. The topology has
    /// already excluded RAM, ECAM, APICs, firmware and the shared pool.
    pub fn reserve(&self, name: &str, base: u64, size: u64) -> Result<()> {
        let end = base
            .checked_add(size)
            .ok_or_else(|| state("PCI BAR overflow"))?;
        let mut spans = lock(&self.spans)?;
        if !size.is_power_of_two()
            || !base.is_multiple_of(size)
            || !self
                .windows
                .iter()
                .any(|w| base >= w.start && end <= w.start + w.size)
        {
            return Err(state(format!("invalid {name} at {base:#x}")));
        }
        if let Some((_, _, other)) = spans.iter().find(|&&(a, b, _)| base < b && end > a) {
            return Err(state(format!("{name} at {base:#x} overlapping {other}")));
        }
        spans.push((base, end, name.to_owned()));
        Ok(())
    }
}
