//! Synchronous firmware block reads. Both front ends share the same media.
use crate::gic::snapshot::Reader;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use vmm_contracts::{
    BlockBackend, BusAccessResult as Access, Gpa, GuestMemory, MmioHandler, VmmError,
};

pub struct VmappleBdif {
    pub(in crate::platform) dma_faults: AtomicU64,
    pub(in crate::platform) mem: Arc<dyn GuestMemory>,
    pub(in crate::platform) disks: [Option<Arc<dyn BlockBackend>>; 2],
}
struct Descriptor {
    addr: Gpa,
    len: u32,
    flags: u32,
}
impl Descriptor {
    fn read(r: &mut Reader<'_>) -> Result<Self, VmmError> {
        Ok(Self {
            addr: Gpa(r.u64()?),
            len: r.u32()?,
            flags: r.u32()?,
        })
    }
}
impl VmappleBdif {
    /// Host diagnostic for unreadable requests or unreachable completion bytes.
    pub fn dma_faults(&self) -> u64 {
        self.dma_faults.load(Ordering::Relaxed)
    }
    fn valid(off: u64, len: usize) -> bool {
        (1..=8).contains(&len) && off <= (2 << 20) - len as u64
    }
    fn transfer(&self, id: usize, sector: Descriptor, data: Descriptor) -> Result<(), VmmError> {
        if sector.len != 16 || data.flags != 0x30001 || data.len == 0 || data.len > 128 << 20 {
            return Err(VmmError::Device("invalid BDIF request".into()));
        }
        let disk = self
            .disks
            .get(id)
            .and_then(Option::as_ref)
            .ok_or_else(|| VmmError::Device("BDIF drive unavailable".into()))?;
        let mut bytes = [0; 16];
        self.mem.read_gpa(sector.addr, &mut bytes)?;
        let start = u64::from(Reader::new(&bytes[8..]).u32()?) * 512;
        if start + u64::from(data.len) > disk.caps().capacity_bytes {
            return Err(VmmError::Device("BDIF request outside media".into()));
        }
        let len = data.len as usize;
        let target = self.mem.pin_range(data.addr, len)?;
        let mut chunk = vec![0; len.min(1 << 20)];
        for offset in (0..len).step_by(chunk.len()) {
            let count = (len - offset).min(chunk.len());
            disk.read_at(start + offset as u64, &mut chunk[..count])?;
            target.write_atomic(offset, &chunk[..count])?;
        }
        Ok(())
    }
    fn execute(&self, id: usize, request: Gpa) -> Result<(), VmmError> {
        let mut bytes = [0; 48];
        self.mem.read_gpa(request, &mut bytes)?;
        let mut r = Reader::new(&bytes);
        let sector = Descriptor::read(&mut r)?;
        let data = Descriptor::read(&mut r)?;
        let status = Descriptor::read(&mut r)?;
        let failed = self.transfer(id, sector, data).is_err();
        self.mem.write_gpa(status.addr, &[u8::from(failed)])
    }
}
impl MmioHandler for VmappleBdif {
    fn mmio_read(&self, off: u64, data: &mut [u8]) -> Access {
        if !Self::valid(off, data.len()) {
            return Access::Fault;
        }
        let value: u64 = match off & 0xffff {
            0 | 0x10 | 0x400 => 1,
            4 => 2,
            8 => 0x420,
            0x420 => match off >> 16 {
                0 => 0x0800_0000,
                1 => 0x10000,
                _ => !0,
            },
            0x434 => 0,
            _ => !0,
        };
        data.copy_from_slice(&value.to_le_bytes()[..data.len()]);
        Access::Handled
    }
    fn mmio_write(&self, off: u64, data: &[u8]) -> Access {
        if !Self::valid(off, data.len()) {
            return Access::Fault;
        }
        if matches!(off, 0x408 | 0x1_0408) {
            let mut bytes = [0; 8];
            bytes[..data.len()].copy_from_slice(data);
            if self
                .execute((off >> 16) as usize, Gpa(u64::from_le_bytes(bytes)))
                .is_err()
            {
                // DMA completion is independent from acceptance of the doorbell.
                self.dma_faults.fetch_add(1, Ordering::Relaxed);
            }
        }
        Access::Handled
    }
}
