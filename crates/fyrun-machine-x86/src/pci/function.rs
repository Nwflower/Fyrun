use super::Pci;
use crate::{Machine, Result, device, invalid};
use fyrun_core::bus::{BusEdit, BusRegionId};
use fyrun_devices::PciSlot;
use fyrun_types::{BusAccessResult as Access, Gpa, MmioHandler, VmStateCodec};
use std::sync::Arc;

/// Bus 0, function 0. The registry serializes CF8/CFC and ECAM writers.
/// Return Fault for invalid guest programming, Err for host failures.
/// Never re-enter configuration space from a callback.
pub trait PciFunction: Send {
    fn config_read(&self, offset: u16, width: usize) -> Result<u32>;
    fn config_write(
        &mut self,
        bars: &BarMapper<'_>,
        offset: u16,
        width: usize,
        value: u32,
    ) -> Result<Access>;
    /// Release old decode windows while stopped, before replaying PCI or GPU state.
    /// Implement both hooks for movable BARs owned by the machine.
    fn unmap_bars(&mut self, _bars: &BarMapper<'_>) -> Result<()> {
        Ok(())
    }
    /// Rebuild routing from loaded config before any codec resumes (including undo).
    fn sync_bars(&mut self, _bars: &BarMapper<'_>) -> Result<()> {
        Ok(())
    }
    /// No codec means that snapshots must be refused while attached.
    fn codec(&self) -> Option<Arc<dyn VmStateCodec>> {
        None
    }
    /// Reserve enabled target windows as part of detached decoding. Extensions
    /// without movable BARs can keep implementing staging_codec alone.
    fn staging_with_bars(&self, _bars: Arc<crate::BarPreflight>) -> Option<Arc<dyn VmStateCodec>> {
        self.staging_codec()
    }
    /// Supply an independent, disposable decoder with the same wire format.
    /// It must not share any writable device, RAM or IRQ state with the VM.
    /// Restore fails closed without one. It is quiesced, loaded and dropped.
    fn staging_codec(&self) -> Option<Arc<dyn VmStateCodec>> {
        None
    }
    /// For state-dependent loads, provide an independent decoder for a
    /// current -> candidate -> current trial before any live mutation.
    fn rollback_decoder(&self) -> Result<Option<Arc<dyn VmStateCodec>>> {
        Ok(None)
    }
}

impl Machine {
    pub fn register_pci(
        &mut self,
        slot: PciSlot,
        function: impl PciFunction + 'static,
    ) -> Result<()> {
        self.idle()?;
        if matches!(slot, PciSlot::ReimsGraphics | PciSlot::Ich9Lpc) {
            return Err(invalid("reserved PCI slot"));
        }
        self.pci
            .add(slot, super::Function::Device(Box::new(function)))
    }
}

/// Borrowed only while the configuration writer holds the registry lock.
pub struct BarMapper<'a> {
    pub(super) pci: &'a Pci,
    pub(super) scanout: u64,
}
impl BarMapper<'_> {
    /// Pass a separate initially empty region per BAR. Moves retain the handler.
    /// Update the device's config image only after Handled.
    pub fn set(
        &self,
        region: &mut Option<BusRegionId>,
        new: Option<Gpa>,
        size: u64,
        handler: Arc<dyn MmioHandler>,
    ) -> Result<Access> {
        let pci = self.pci;
        let scanout = self.scanout;
        let bus = pci
            .bus
            .upgrade()
            .ok_or_else(|| device("PCI bus detached"))?;
        if let Some(Gpa(base)) = new {
            let l = pci.layout;
            if !size.is_power_of_two()
                || !base.is_multiple_of(size)
                || base.checked_add(size).is_none()
            {
                return Ok(Access::Fault);
            }
            if !(base >= l.pci_mmio32_base && base + size <= l.pci_mmio32_base + l.pci_mmio32_size
                || pci
                    .mmio64
                    .is_some_and(|w| base >= w.base && base + size <= w.base + w.size))
                || (scanout != 0
                    && base + size > scanout
                    && base < scanout + fyrun_gpu_reims::BAR5_SIZE)
                || pci
                    .mem
                    .host_mappings()?
                    .iter()
                    .any(|(_, g, m)| g.0 < base + size && base < g.0 + m.byte_len)
                || bus.snapshot()?.mmio().entries().iter().any(|e| {
                    Some(e.id) != *region && e.base.0 < base + size && base < e.base.0 + e.size
                })
            {
                return Ok(Access::Fault);
            }
        }
        // Publish only after validation. A conflicting edit leaves both routing
        // and configuration untouched. The PCI lock serializes other BAR writers.
        match (*region, new) {
            (Some(id), Some(new_base)) => {
                bus.apply_batch(&[BusEdit::RemapMmio {
                    id,
                    new_base,
                    new_size: size,
                }])?;
            }
            (Some(id), None) => {
                bus.apply_batch(&[BusEdit::UnregisterMmio(id)])?;
                *region = None;
            }
            (None, Some(base)) => *region = Some(bus.register_mmio(base, size, handler)?),
            (None, None) => {}
        }

        Ok(Access::Handled)
    }
}
