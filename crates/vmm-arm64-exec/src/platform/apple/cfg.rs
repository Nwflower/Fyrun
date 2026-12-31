//! VirtualMac firmware configuration page. Writes never alter reset defaults.
use crate::platform::{Arm64MachineConfig, NET_MAC};
use std::sync::{Mutex, MutexGuard};
use vmm_contracts::{BusAccessResult as Access, MmioHandler, VmmError};

pub const SIZE: usize = 65536;
pub struct VmappleCfg {
    initial: Vec<u8>,
    bytes: Mutex<Vec<u8>>,
}
impl VmappleCfg {
    pub(in crate::platform) fn new(config: &Arm64MachineConfig, ecid: u64, seed: u32) -> Self {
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
        Self {
            bytes: Mutex::new(initial.clone()),
            initial,
        }
    }
    pub fn reset(&self) -> Result<(), VmmError> {
        self.lock()?.copy_from_slice(&self.initial);
        Ok(())
    }
    pub(in crate::platform) fn lock(&self) -> Result<MutexGuard<'_, Vec<u8>>, VmmError> {
        self.bytes
            .lock()
            .map_err(|_| VmmError::Device("CFG lock poisoned".into()))
    }
    fn access(&self, off: u64, len: usize, access: impl FnOnce(&mut [u8])) -> Access {
        let Ok(mut page) = self.lock() else {
            return Access::Fault;
        };
        if off >= SIZE as u64 || len > SIZE - off as usize || len == 0 {
            return Access::Fault;
        }
        access(&mut page[off as usize..off as usize + len]);
        Access::Handled
    }
}
impl MmioHandler for VmappleCfg {
    fn mmio_read(&self, off: u64, data: &mut [u8]) -> Access {
        self.access(off, data.len(), |bytes| data.copy_from_slice(bytes))
    }
    fn mmio_write(&self, off: u64, data: &[u8]) -> Access {
        self.access(off, data.len(), |bytes| bytes.copy_from_slice(data))
    }
}
