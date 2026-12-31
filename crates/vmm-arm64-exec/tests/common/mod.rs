#![allow(dead_code)]
pub mod fdt;
mod harness;
pub use harness::*;

use vmm_arm64_exec::*;
use vmm_contracts::{BusAccessResult, Gpa, VmmError};

#[derive(Clone, Default)]
pub struct Bus {
    pub start: u64,
    pub ram: Vec<u8>,
    pub uart: Vec<u8>,
    pub clocks: u64,
}

impl Bus {
    pub fn new(len: usize) -> Self {
        Self {
            ram: vec![0; len],
            ..Self::default()
        }
    }
    fn range(&mut self, gpa: Gpa, len: usize) -> Option<&mut [u8]> {
        let index = gpa.0.checked_sub(self.start)? as usize;
        self.ram.get_mut(index..index.checked_add(len)?)
    }
}

impl Platform for Bus {
    fn read(&mut self, gpa: Gpa, buf: &mut [u8]) -> Result<BusAccessResult, VmmError> {
        let Some(bytes) = self.range(gpa, buf.len()) else {
            return Ok(BusAccessResult::Unmapped);
        };
        buf.copy_from_slice(bytes);
        Ok(BusAccessResult::Handled)
    }
    fn write(&mut self, gpa: Gpa, buf: &[u8]) -> Result<BusAccessResult, VmmError> {
        if gpa.0 == 0x0900_0000 && buf.len() == 4 {
            self.uart.push(buf[0]);
        } else if let Some(bytes) = self.range(gpa, buf.len()) {
            bytes.copy_from_slice(buf);
        } else {
            return Ok(BusAccessResult::Fault);
        }
        Ok(BusAccessResult::Handled)
    }
    fn hvc(&mut self, _vcpu: u16, imm: u16, x: &mut [u64; 31]) -> Result<HvcOutcome, VmmError> {
        Ok(if imm == 0 && x[0] == 0x8400_0008 {
            HvcOutcome::SystemOff
        } else {
            HvcOutcome::Exit
        })
    }
    fn cntvct(&mut self, vcpu: u16, retired: u64) -> Result<u64, VmmError> {
        self.clocks += 1;
        Ok(u64::from(vcpu) * 1000000 + retired)
    }
    fn is_ram_pa(&self, gpa: Gpa, len: usize) -> bool {
        let Some(index) = gpa.0.checked_sub(self.start) else {
            return false;
        };
        index
            .checked_add(len as u64)
            .is_some_and(|end| end <= self.ram.len() as u64)
    }
}

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
pub struct LeaseBus {
    pub start: u64,
    pub len: usize,
    pub mem: std::sync::Arc<vmm_core::memory::GuestMemoryManager>,
    lease: vmm_core::memory::RegionLease,
    pub uart: Vec<u8>,
    pub clocks: u64,
}

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
impl Clone for LeaseBus {
    fn clone(&self) -> Self {
        let lease = self.mem.acquire_lease(Gpa(self.start), self.len).unwrap();
        Self {
            start: self.start,
            len: self.len,
            mem: self.mem.clone(),
            lease,
            uart: self.uart.clone(),
            clocks: self.clocks,
        }
    }
}

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
impl LeaseBus {
    #[allow(dead_code)]
    pub fn from_bus(bus: &Bus) -> Self {
        use std::sync::Arc;
        use vmm_contracts::{AddressRangeKind, MemoryLayout, MemoryProt};
        use vmm_core::memory::{AlignedBacking, GuestMemoryManager};
        let len = bus.ram.len().max(0x1000);
        let mut layout = MemoryLayout::linux_default();
        if bus.start + len as u64 > layout.low_ram_limit {
            layout.low_ram_limit = (bus.start + len as u64).next_multiple_of(0x1000);
        }
        let mem = Arc::new(GuestMemoryManager::empty(layout).unwrap());
        let backing = Arc::new(AlignedBacking::allocate(len.next_multiple_of(0x1000)).unwrap());
        mem.map_region_slice(
            Gpa(bus.start),
            backing,
            0,
            len as u64,
            AddressRangeKind::Ram,
            MemoryProt::RWX,
            false,
        )
        .unwrap();
        let lease = mem.acquire_lease(Gpa(bus.start), len).unwrap();
        if !bus.ram.is_empty() {
            lease.write(0, &bus.ram).unwrap();
        }
        Self {
            start: bus.start,
            len,
            mem,
            lease,
            uart: bus.uart.clone(),
            clocks: bus.clocks,
        }
    }

    #[allow(dead_code)]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = vec![0u8; self.len];
        self.lease.read(0, &mut out).unwrap();
        out
    }

    fn offset(&self, gpa: Gpa, len: usize) -> Option<usize> {
        let idx = gpa.0.checked_sub(self.start)? as usize;
        (idx.checked_add(len)? <= self.len).then_some(idx)
    }
}

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
impl Platform for LeaseBus {
    fn read(&mut self, gpa: Gpa, buf: &mut [u8]) -> Result<BusAccessResult, VmmError> {
        let Some(off) = self.offset(gpa, buf.len()) else {
            return Ok(BusAccessResult::Unmapped);
        };
        self.lease.read(off, buf)?;
        Ok(BusAccessResult::Handled)
    }
    fn write(&mut self, gpa: Gpa, buf: &[u8]) -> Result<BusAccessResult, VmmError> {
        if gpa.0 == 0x0900_0000 && buf.len() == 4 {
            self.uart.push(buf[0]);
            return Ok(BusAccessResult::Handled);
        }
        let Some(off) = self.offset(gpa, buf.len()) else {
            return Ok(BusAccessResult::Fault);
        };
        self.lease.write(off, buf)?;
        Ok(BusAccessResult::Handled)
    }
    fn hvc(&mut self, _vcpu: u16, imm: u16, x: &mut [u64; 31]) -> Result<HvcOutcome, VmmError> {
        Ok(if imm == 0 && x[0] == 0x8400_0008 {
            HvcOutcome::SystemOff
        } else {
            HvcOutcome::Exit
        })
    }
    fn cntvct(&mut self, vcpu: u16, retired: u64) -> Result<u64, VmmError> {
        self.clocks += 1;
        Ok(u64::from(vcpu) * 1000000 + retired)
    }
    fn is_ram_pa(&self, gpa: Gpa, len: usize) -> bool {
        self.offset(gpa, len).is_some()
    }
    fn read_ram_scalar(&mut self, pa: Gpa, bytes: &mut [u8]) -> Result<bool, VmmError> {
        let len = bytes.len();
        if !matches!(len, 1 | 2 | 4 | 8) || !pa.0.is_multiple_of(len as u64) {
            return Ok(false);
        }
        let Some(off) = self.offset(pa, len) else {
            return Ok(false);
        };
        self.lease.read(off, bytes)?;
        Ok(true)
    }
    fn write_ram_scalar(&mut self, pa: Gpa, bytes: &[u8]) -> Result<bool, VmmError> {
        let len = bytes.len();
        if !matches!(len, 1 | 2 | 4 | 8) || !pa.0.is_multiple_of(len as u64) {
            return Ok(false);
        }
        let Some(off) = self.offset(pa, len) else {
            return Ok(false);
        };
        self.lease.write(off, bytes)?;
        Ok(true)
    }
}

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
impl jit::JitPlatform for LeaseBus {
    fn ram(&self) -> Option<jit::Ram<'_>> {
        Some(jit::Ram::Lease(&self.lease))
    }
}
