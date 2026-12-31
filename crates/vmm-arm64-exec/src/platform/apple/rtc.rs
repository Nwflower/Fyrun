//! AVP clock anchored once at power-on, advancing only with guest time.
use crate::platform::{timer::GenericTimer, vmapple_misc::aligned};
use std::{
    sync::{Arc, Mutex, MutexGuard},
    time::SystemTime,
};
use vmm_contracts::{BusAccessResult as Access, MmioHandler, VmmError};

pub struct VmappleRtc {
    timer: Arc<GenericTimer>,
    freq: u64,
    // epoch, control, interrupt enable
    registers: Mutex<[u64; 3]>,
}
impl VmappleRtc {
    pub(in crate::platform) fn new(timer: Arc<GenericTimer>) -> Result<Self, VmmError> {
        let epoch = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_err(|e| VmmError::Device(format!("AVP epoch: {e}")))?
            .as_micros() as u64;
        Ok(Self {
            freq: timer.freq()?,
            timer,
            registers: Mutex::new([epoch, 0, 0]),
        })
    }
    pub(in crate::platform) fn lock(&self) -> Result<MutexGuard<'_, [u64; 3]>, VmmError> {
        self.registers
            .lock()
            .map_err(|_| VmmError::Device("AVP clock lock poisoned".into()))
    }
    fn access(&self, off: u64, bytes: &mut [u8], write: bool) -> Access {
        if bytes.len() < 4 || !aligned(off, bytes.len(), 4096) {
            return Access::Fault;
        }
        let Ok(mut regs) = self.lock() else {
            return Access::Fault;
        };
        let index = match off & !7 {
            0x18 => Some(1),
            0x20 => Some(2),
            _ => None,
        };
        let mut value = match off & !7 {
            0 => {
                let Ok(now) = self.timer.now() else {
                    return Access::Fault;
                };
                let us = u128::from(now) * 1_000_000 / u128::from(self.freq);
                regs[0].saturating_add(us.min(u128::from(u64::MAX)) as u64)
            }
            0x40 => 0xf001,
            _ => index.map_or(0, |i| regs[i]),
        }
        .to_le_bytes();
        let start = (off & 7) as usize;
        let part = &mut value[start..start + bytes.len()];
        if !write {
            bytes.copy_from_slice(part)
        } else if let Some(i) = index {
            part.copy_from_slice(bytes);
            regs[i] = u64::from_le_bytes(value)
        }
        Access::Handled
    }
}
impl MmioHandler for VmappleRtc {
    fn mmio_read(&self, off: u64, data: &mut [u8]) -> Access {
        self.access(off, data, false)
    }
    fn mmio_write(&self, off: u64, data: &[u8]) -> Access {
        if data.len() > 8 {
            return Access::Fault;
        }
        let mut buf = [0; 8];
        buf[..data.len()].copy_from_slice(data);
        self.access(off, &mut buf[..data.len()], true)
    }
}
