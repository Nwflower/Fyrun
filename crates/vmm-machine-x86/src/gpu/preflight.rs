//! Reconstruct the actual GPU codec and its private display on a second
//! worker. Backing validation needs the target mapping geometry, never RAM data.
use crate::{Result, lock, vmstate::state};
use std::sync::{Arc, Mutex};
use vmm_contracts::{
    AddressRange, AddressRangeKind, Gpa, GuestMemory, IrqSink, MemoryLayout, PinnedGuestSlice,
};
use vmm_core::memory::GuestMemoryManager;
use vmm_devices::virtio::{FramePublisher, GpuDisplayConfig, VirtioGpuBackend, VirtioPci};

#[derive(Clone)]
pub(crate) struct GpuModel {
    pub config: GpuDisplayConfig,
    pub make: Arc<dyn Fn(FramePublisher) -> Result<Box<dyn VirtioGpuBackend>> + Send + Sync>,
    pub ranges: Arc<[AddressRange]>,
}
impl GpuModel {
    pub fn decoder(self, irq: Arc<dyn IrqSink>, gsi: u32) -> Result<VirtioPci> {
        let mem = Arc::new(PinGeometry {
            ranges: self.ranges,
            scratch: Mutex::new(GuestMemoryManager::empty(MemoryLayout::macos_q35())?),
        });
        VirtioPci::gpu_with_backend(mem, irq, gsi, self.config, move |frames| {
            (self.make)(frames)
        })
    }
}

struct PinGeometry {
    ranges: Arc<[AddressRange]>,
    scratch: Mutex<GuestMemoryManager>,
}
impl GuestMemory for PinGeometry {
    fn ram_size(&self) -> u64 {
        self.ranges
            .iter()
            .filter(|r| r.kind == AddressRangeKind::Ram)
            .map(|r| r.size)
            .sum()
    }
    fn pin_range(&self, gpa: Gpa, len: usize) -> Result<PinnedGuestSlice> {
        // Soft2D only pins during restore. Leases can share a zero-filled
        // scratch interval. Geometric growth bounds retained old allocations.
        let end = gpa
            .0
            .checked_add(len as u64)
            .ok_or_else(|| state("GPU pin overflow"))?;
        if len == 0
            || len > 128 << 20
            || !self.ranges.iter().any(|r| {
                matches!(r.kind, AddressRangeKind::Ram | AddressRangeKind::Firmware)
                    && gpa.0 >= r.start
                    && end <= r.start + r.size
            })
        {
            return Err(state("invalid GPU backing range"));
        }
        let mut mem = lock(&self.scratch)?;
        if mem.ram_size() < len as u64 {
            *mem = GuestMemoryManager::new_ram(
                MemoryLayout::macos_q35(),
                len.max(4096).next_power_of_two() as u64,
            )?;
        }
        mem.pin_range(Gpa(0), len)
    }
    fn read_gpa(&self, _: Gpa, _: &mut [u8]) -> Result<()> {
        Err(state("GPU preflight DMA read"))
    }
    fn write_gpa(&self, _: Gpa, _: &[u8]) -> Result<()> {
        Err(state("GPU preflight DMA write"))
    }
    fn load_u16_atomic(&self, _: Gpa) -> Result<u16> {
        Err(state("GPU preflight ring read"))
    }
    fn store_u16_atomic(&self, _: Gpa, _: u16) -> Result<()> {
        Err(state("GPU preflight ring write"))
    }
}
