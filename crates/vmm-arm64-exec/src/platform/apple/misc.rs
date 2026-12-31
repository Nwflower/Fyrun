//! Firmware is a separate RWX region so instruction fetch and DMA share one backing.
use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};
use vmm_contracts::{
    AddressRangeKind, BusAccessResult as Access, Gpa, GuestMemory, MemoryProt, MmioHandler,
    VmmError,
};
use vmm_core::memory::{AlignedBacking, GuestMemoryManager, RegionLease};

pub const FW_BASE: u64 = 0x10_0000;
pub const FW_SIZE: u64 = 1 << 20;
pub struct VmappleFirmware {
    memory: Arc<GuestMemoryManager>,
    image: Vec<u8>,
}
impl VmappleFirmware {
    pub(in crate::platform) fn map(
        memory: Arc<GuestMemoryManager>,
        mut image: Vec<u8>,
    ) -> Result<Self, VmmError> {
        if image.len() > FW_SIZE as usize {
            return Err(VmmError::InvalidConfig(
                "vmapple firmware exceeds 1 MiB".into(),
            ));
        }
        image.resize(FW_SIZE as usize, 0);
        let backing = Arc::new(AlignedBacking::allocate(image.len())?);
        memory.map_region_slice(
            Gpa(FW_BASE),
            backing,
            0,
            FW_SIZE,
            AddressRangeKind::Firmware,
            MemoryProt::RWX,
            true,
        )?;
        let fw = Self { memory, image };
        fw.reset()?;
        Ok(fw)
    }
    pub fn reset(&self) -> Result<(), VmmError> {
        self.restore(&self.image)
    }
    pub(in crate::platform) fn lease(&self) -> Result<RegionLease, VmmError> {
        self.memory.acquire_lease(Gpa(FW_BASE), FW_SIZE as usize)
    }
    pub(in crate::platform) fn save(&self, out: &mut [u8]) -> Result<(), VmmError> {
        self.memory.read_gpa(Gpa(FW_BASE), out)
    }
    pub(in crate::platform) fn restore(&self, image: &[u8]) -> Result<(), VmmError> {
        self.memory.write_gpa(Gpa(FW_BASE), image)
    }
}

pub(in crate::platform) fn aligned(offset: u64, len: usize, size: u64) -> bool {
    matches!(len, 1 | 2 | 4 | 8) && offset.is_multiple_of(len as u64) && offset < size
}
pub struct VmappleDmaConfig;
impl MmioHandler for VmappleDmaConfig {
    fn mmio_read(&self, off: u64, data: &mut [u8]) -> Access {
        data.fill(0);
        self.mmio_write(off, data)
    }
    fn mmio_write(&self, off: u64, data: &[u8]) -> Access {
        if aligned(off, data.len(), 8) {
            Access::Handled
        } else {
            Access::Fault
        }
    }
}

#[derive(Default)]
pub struct PvPanic(AtomicU8);
impl PvPanic {
    pub fn events(&self) -> u8 {
        self.0.load(Ordering::Acquire)
    }
    pub(in crate::platform) fn restore(&self, events: u8) {
        self.0.store(events, Ordering::Release);
    }
}
impl MmioHandler for PvPanic {
    fn mmio_read(&self, off: u64, data: &mut [u8]) -> Access {
        if !aligned(off, data.len(), 2) {
            return Access::Fault;
        }
        data.fill(0);
        if off == 0 {
            data[0] = 3
        }
        Access::Handled
    }
    fn mmio_write(&self, off: u64, data: &[u8]) -> Access {
        if !aligned(off, data.len(), 2) {
            return Access::Fault;
        }
        if off == 0 {
            self.0.fetch_or(data[0] & 3, Ordering::AcqRel);
        }
        Access::Handled
    }
}
