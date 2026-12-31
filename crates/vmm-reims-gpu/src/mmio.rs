use super::{Layout, Live, ReimsGpu, error, lock, pci::ROM};
use std::sync::Weak;
use std::sync::atomic::{AtomicBool, Ordering};
use vmm_contracts::{BusAccessResult, MmioHandler, VmmError};

pub(super) struct Handler {
    pub device: Weak<ReimsGpu>,
    pub bar: u8,
    pub active: AtomicBool,
}

impl Handler {
    fn access(
        &self,
        offset: u64,
        width: usize,
        f: impl FnOnce(&ReimsGpu, &Live, bool) -> Result<(), VmmError>,
    ) -> BusAccessResult {
        // An immutable bus snapshot can outlive a BAR move or decode disable.
        if !self.active.load(Ordering::Acquire) {
            return BusAccessResult::Unmapped;
        }
        let Some(device) = self.device.upgrade() else {
            return BusAccessResult::Unmapped;
        };
        if device.host.paused() {
            return BusAccessResult::Fault;
        }
        let msix = self.bar == 0 && offset >= Layout::BAR0_MSIX_OFFSET;
        let limit = if self.bar == 0 {
            Layout::BAR0_REGISTERS_SIZE
        } else {
            Layout::BAR4_DOORBELLS_SIZE
        };
        if self.bar as usize != ROM
            && (!(width == 4 || (width == 8 && msix))
                || !offset.is_multiple_of(4)
                || offset > limit - width as u64)
        {
            return BusAccessResult::Fault;
        }
        let result = device.access(|live| {
            // The lifecycle writer may have retired this snapshot while we
            // waited for admission. Keep the read side through dispatch.
            if !self.active.load(Ordering::Acquire) {
                return Ok(BusAccessResult::Unmapped);
            }
            if live.quiesced {
                return Ok(BusAccessResult::Fault);
            }
            if self.bar as usize == ROM
                && (!matches!(width, 1 | 2 | 4 | 8)
                    || offset
                        .checked_add(width as u64)
                        .is_none_or(|end| end > live.rom.len() as u64))
            {
                return Ok(BusAccessResult::Fault);
            }
            f(&device, live, msix)?;
            Ok(BusAccessResult::Handled)
        });
        match result {
            Ok(result) => result,
            Err(_) if device.host.closed() => BusAccessResult::Unmapped,
            Err(e) => {
                device.host.fail(e);
                BusAccessResult::Fault
            }
        }
    }
}

impl MmioHandler for Handler {
    fn mmio_read(&self, offset: u64, data: &mut [u8]) -> BusAccessResult {
        self.access(offset, data.len(), |device, live, msix| {
            if self.bar as usize == ROM {
                let start = offset as usize;
                data.copy_from_slice(&live.rom[start..start + data.len()]);
            } else if msix {
                lock(&device.host.msix)?.read(offset, data);
            } else if self.bar == 4 {
                data.fill(0);
            } else {
                data.copy_from_slice(&live.backend.mmio_read(offset).to_le_bytes());
            }
            Ok(())
        })
    }
    fn mmio_write(&self, offset: u64, data: &[u8]) -> BusAccessResult {
        self.access(offset, data.len(), |device, live, msix| {
            if self.bar as usize == ROM {
                return Ok(());
            }
            if msix {
                let msg = lock(&device.host.msix)?.write(offset, data);
                device.host.signal(msg)?;
            } else {
                let value = u32::from_le_bytes(data.try_into().map_err(error)?);
                if self.bar == 4 {
                    live.backend.doorbell_write(offset, value);
                } else {
                    // Native register writes can synchronously raise MSI-X or drop routes.
                    live.backend.mmio_write(offset, value);
                }
            }
            if self.bar == 0 && live.scanouts.is_some() {
                // Order the backend's open-state store before sampling the
                // reconciler's changing flag. See the paired fence in Bars.
                std::sync::atomic::fence(Ordering::SeqCst);
                let open = live.backend.scanouts_open();
                if !live.bar5_changing.load(Ordering::Acquire)
                    && open == live.bar5_mapped.load(Ordering::Acquire)
                {
                    return Ok(());
                }
                let pci = lock(&live.pci)?;
                let mut bars = lock(&device.host.bars)?;
                bars.refresh_scanouts(&device.host, live, &pci)?;
            }
            Ok(())
        })
    }
}
