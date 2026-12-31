//! PCI INTx and MSI-X routing for LinuxVirt ITS and VirtualMac MSI frames.
use crate::gic::{GITS_TRANSLATER, GITS_TRANSLATER_OFFSET, GicV3, ITS_SIZE};
use crate::smp::VcpuWake;
use std::sync::{Arc, Mutex, MutexGuard};
use vmm_contracts::{GicV3InterruptSink, GicV3IrqKind, IrqSink, MsiMessage, VmmError};

pub const ITS_BASE: u64 = 0x0808_0000;
pub const GITS_TRANSLATER_GPA: u64 = ITS_BASE + GITS_TRANSLATER_OFFSET;

/// PCI INTx GSI: SPI index for `(slot, pin)`; INTID = 32 + GSI.
pub fn pci_intx_gsi(slot: u8, pin: u8) -> u32 {
    32 + u32::from(slot) * 4 + u32::from(pin)
}

pub fn vmapple_pci_intx_gsi(slot: u8, pin: u8) -> u32 {
    0x20 + (u32::from(slot) + u32::from(pin)) % 16
}

pub(super) fn routed_gsi(gic: &GicV3, slot: u8, pin: u8) -> u32 {
    if gic.v2m().is_some() {
        vmapple_pci_intx_gsi(slot, pin)
    } else {
        pci_intx_gsi(slot, pin)
    }
}

pub(super) fn route_msi(gic: &GicV3, device_id: u32, msg: MsiMessage) -> Result<bool, VmmError> {
    if let Some(frame) = gic.v2m() {
        if msg.address == crate::gic::v2m::GICV2M_SETSPI_NS {
            frame.trigger_spi(msg.data)?;
        }
    } else if GicIrqSink::is_its_doorbell(msg.address) {
        gic.deliver_msi(device_id, msg.data)?;
        return Ok(true);
    }
    Ok(false)
}

pub fn pci_intx_intid(slot: u8, pin: u8) -> u32 {
    32 + pci_intx_gsi(slot, pin)
}

/// PCI RequesterID (BDF) used as the GICv3 ITS DeviceID for MSI-X translation.
pub fn pci_requester_id(slot: u8, function: u8) -> u32 {
    (u32::from(slot) << 3) | u32::from(function)
}

// Each swizzled SPI has four possible pins in each of the two 16-slot banks.
#[derive(Default)]
pub(super) struct IntxSources(Mutex<[u8; 16]>);
impl IntxSources {
    pub(super) fn lock(&self) -> Result<MutexGuard<'_, [u8; 16]>, VmmError> {
        self.0
            .lock()
            .map_err(|_| VmmError::Device("PCI INTx lock poisoned".into()))
    }
}

pub struct GicIrqSink {
    shared: Option<(Arc<IntxSources>, u8)>,
    gic: Arc<GicV3>,
    gsi: u32,
    device_id: u32,
    wake: Option<Arc<VcpuWake>>,
}

impl GicIrqSink {
    pub fn new(gic: Arc<GicV3>, gsi: u32, device_id: u32) -> Arc<Self> {
        Self::with_wake(gic, gsi, device_id, None, None)
    }

    pub(super) fn with_wake(
        gic: Arc<GicV3>,
        gsi: u32,
        device_id: u32,
        wake: Option<Arc<VcpuWake>>,
        shared: Option<(Arc<IntxSources>, u8)>,
    ) -> Arc<Self> {
        Arc::new(Self {
            gic,
            gsi,
            device_id,
            wake,
            shared,
        })
    }

    pub fn is_its_doorbell(address: u64) -> bool {
        address == GITS_TRANSLATER_GPA || address == ITS_BASE + GITS_TRANSLATER
    }
}

impl IrqSink for GicIrqSink {
    fn set_gsi_level(&self, gsi: u32, high: bool) -> Result<(), VmmError> {
        if gsi != self.gsi {
            return Err(VmmError::InvalidConfig(format!(
                "INTx GSI {gsi} does not match sink GSI {}",
                self.gsi
            )));
        }
        if let Some((sources, bit)) = &self.shared {
            let mut inputs = sources.lock()?;
            let mask = &mut inputs[(gsi - 32) as usize];
            let next = if high { *mask | bit } else { *mask & !bit };
            if (next != 0) != (*mask != 0) {
                self.gic
                    .set_irq(GicV3IrqKind::Spi, 32 + gsi, None, next != 0)?;
            }
            *mask = next;
        } else {
            self.gic.set_irq(GicV3IrqKind::Spi, 32 + gsi, None, high)?;
        }
        if high && let Some(wake) = &self.wake {
            wake.notify_all();
        }
        Ok(())
    }

    fn signal_msi(&self, msg: MsiMessage) -> Result<(), VmmError> {
        if route_msi(&self.gic, self.device_id, msg)?
            && let Some(wake) = &self.wake
        {
            wake.notify_all();
        }
        Ok(())
    }
}

/// Validates the ITS MMIO window size is exposed for platform constants.
pub const ITS_MMIO_SIZE: u64 = ITS_SIZE;
