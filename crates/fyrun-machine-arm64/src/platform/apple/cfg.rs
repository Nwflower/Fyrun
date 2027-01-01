//! VirtualMac firmware configuration page. Writes never alter reset defaults.
use crate::platform::{Arm64MachineConfig, NET_MAC};
use fyrun_memory::{AlignedBacking, GuestMemoryManager};
use fyrun_types::{
    AddressRangeKind, BusAccessResult as Access, Gpa, GuestMemory, MemoryProt, MmioHandler,
    VmmError,
};
use std::sync::{Arc, Mutex};

pub const BASE: Gpa = Gpa(0x0040_0000);

pub const SIZE: usize = 65536;
enum Page {
    Local(Mutex<Vec<u8>>),
    Mapped(Arc<GuestMemoryManager>),
}

pub struct VmappleCfg {
    initial: Vec<u8>,
    page: Page,
}
impl VmappleCfg {
    pub(in crate::platform) fn new(
        config: &Arm64MachineConfig,
        ecid: u64,
        seed: u32,
        memory: Option<Arc<GuestMemoryManager>>,
    ) -> Result<Self, VmmError> {
        let mut initial = vec![0; SIZE];
        let count = u32::from(config.vcpu_count);
        for (off, value) in [
            (0, 2),
            (4, count),
            (8, 1),
            (12, 1),
            (16, 0x20),
            (0x2c, 1),
            (0x30, 1),
            (0x38, seed.max(1)),
            (0x580, 1),
        ] {
            initial[off..off + 4].copy_from_slice(&value.to_le_bytes());
        }
        initial[24..32].copy_from_slice(&ecid.to_le_bytes());
        initial[32..40].copy_from_slice(&config.platform.ram_size.to_le_bytes());
        for (idx, mac) in initial[0x40..0x60]
            .as_chunks_mut::<8>()
            .0
            .iter_mut()
            .enumerate()
        {
            mac[..6].copy_from_slice(&NET_MAC);
            mac[5] += idx as u8;
        }
        for (index, cpu) in initial[0x100..0x300]
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .take(count as usize)
            .enumerate()
        {
            cpu.copy_from_slice(&(index as u32).to_le_bytes());
        }
        let serial = config.platform.serial_number.as_bytes();
        for (off, value) in [
            (0x500, &serial[..serial.len().min(31)]),
            (0x520, b"D/A"),
            (0x540, b"VM0001"),
            (0x584, b"Apple M1 (Virtual)"),
        ] {
            initial[off..off + value.len()].copy_from_slice(value);
        }
        let page = if let Some(mem) = memory {
            mem.map_region_slice(
                BASE,
                Arc::new(AlignedBacking::allocate(SIZE)?),
                0,
                SIZE as u64,
                AddressRangeKind::Reserved,
                MemoryProt::RW,
                false,
            )?;
            mem.write_gpa(BASE, &initial)?;
            Page::Mapped(mem)
        } else {
            Page::Local(Mutex::new(initial.clone()))
        };
        Ok(Self { page, initial })
    }

    pub fn reset(&self) -> Result<(), VmmError> {
        self.write(0, &self.initial)
    }

    fn range(off: u64, len: usize) -> Result<std::ops::Range<usize>, VmmError> {
        if off >= SIZE as u64 || len == 0 || len > SIZE - off as usize {
            return Err(VmmError::Device("invalid CFG access".into()));
        }
        Ok(off as usize..off as usize + len)
    }

    pub(super) fn read(&self, off: u64, data: &mut [u8]) -> Result<(), VmmError> {
        let range = Self::range(off, data.len())?;
        match &self.page {
            Page::Local(bytes) => {
                let bytes = bytes
                    .lock()
                    .map_err(|_| VmmError::Device("CFG lock poisoned".into()))?;
                data.copy_from_slice(&bytes[range]);
                Ok(())
            }
            Page::Mapped(mem) => mem.read_gpa(Gpa(BASE.0 + off), data),
        }
    }

    pub(super) fn write(&self, off: u64, data: &[u8]) -> Result<(), VmmError> {
        let range = Self::range(off, data.len())?;
        match &self.page {
            Page::Local(bytes) => {
                let mut bytes = bytes
                    .lock()
                    .map_err(|_| VmmError::Device("CFG lock poisoned".into()))?;
                bytes[range].copy_from_slice(data);
                Ok(())
            }
            Page::Mapped(mem) => mem.write_gpa(Gpa(BASE.0 + off), data),
        }
    }
}

impl MmioHandler for VmappleCfg {
    fn mmio_read(&self, off: u64, data: &mut [u8]) -> Access {
        self.read(off, data)
            .map_or(Access::Fault, |()| Access::Handled)
    }
    fn mmio_write(&self, off: u64, data: &[u8]) -> Access {
        self.write(off, data)
            .map_or(Access::Fault, |()| Access::Handled)
    }
}
