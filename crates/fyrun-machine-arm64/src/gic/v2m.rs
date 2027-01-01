//! MSI frame for VirtualMac. SPI numbers are relative to the first shared INTID.
use super::{GicV3, device_err, state};
use crate::smp::VcpuWake;
use fyrun_types::{BusAccessResult as Access, MmioHandler, VmmError};
use std::sync::{Arc, Weak};

pub const BASE: u64 = 0x1fff_0000;
pub const GICV2M_SETSPI_NS: u64 = BASE + 0x40;
const FIRST: u32 = 0x80;
const FIRST_INTID: u32 = FIRST + state::SPI_FIRST;
const COUNT: u32 = 128;

pub struct GicV2m {
    controller: Weak<GicV3>,
    wake: Arc<VcpuWake>,
    macos_compat: bool,
}

impl GicV3 {
    pub fn v2m(&self) -> Option<&Arc<GicV2m>> {
        self.v2m.get()
    }
}

impl GicV2m {
    pub fn new(
        gic: &Arc<GicV3>,
        wake: Arc<VcpuWake>,
        macos_compat: bool,
    ) -> Result<Arc<Self>, VmmError> {
        let frame = Arc::new(Self {
            controller: Arc::downgrade(gic),
            wake,
            macos_compat,
        });
        gic.v2m
            .set(frame.clone())
            .map_err(|_| device_err("duplicate MSI frame"))?;
        Ok(frame)
    }

    pub fn trigger_spi(&self, value: u32) -> Result<(), VmmError> {
        let intid = value & 0x3ff;
        if (FIRST_INTID..FIRST_INTID + COUNT).contains(&intid) {
            let gic = self
                .controller
                .upgrade()
                .ok_or_else(|| device_err("disconnected MSI frame"))?;
            if let Some(sink) = gic.spi_sink.get() {
                sink(intid - state::SPI_FIRST, super::SpiSignal::Pulse);
                return Ok(());
            }
            // Latch one edge under the distributor lock, independent of ICFGR.
            let mut st = gic.lock()?;
            state::bits_set(
                &mut st.dist.pending,
                (intid - state::SPI_FIRST) as usize,
                true,
            );
            gic.refresh_flags(&st);
            drop(st);
            self.wake.notify_all();
        }
        Ok(())
    }
}

impl MmioHandler for GicV2m {
    fn mmio_read(&self, off: u64, out: &mut [u8]) -> Access {
        if out.len() != 4 || off & 3 != 0 || off >= 0x10000 {
            return Access::Fault;
        }
        let value = match off {
            8 => (u32::from(self.macos_compat) << 31) | (FIRST_INTID << 16) | COUNT,
            0xfcc => 0x43b,
            _ => 0,
        };
        out.copy_from_slice(&value.to_le_bytes());
        Access::Handled
    }
    fn mmio_write(&self, off: u64, data: &[u8]) -> Access {
        if !matches!(data.len(), 2 | 4) || !off.is_multiple_of(data.len() as u64) || off >= 0x10000
        {
            return Access::Fault;
        }
        // The low halfword contains the complete 10-bit INTID for either width.
        if off == 0x40
            && self
                .trigger_spi(u32::from(u16::from_le_bytes([data[0], data[1]])))
                .is_err()
        {
            return Access::Fault;
        }
        Access::Handled
    }
}
