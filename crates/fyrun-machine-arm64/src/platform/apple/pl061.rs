//! PL061 with active-high button on input 3. Unconnected pins are pulled down.
use crate::platform::vmapple_machine::Spi;
use fyrun_types::{BusAccessResult as Access, MmioHandler, VmmError};
use std::sync::{Mutex, MutexGuard};

#[derive(Default, Clone, Copy)]
pub(in crate::platform) struct Registers {
    output: u8,
    direction: u8,
    sense: u8,
    both: u8,
    event: u8,
    enable: u8,
    edges: u8,
    alternate: u8,
}
impl Registers {
    fn raw(&self, input: u8) -> u8 {
        (self.edges & !self.sense | (self.sense & !(input ^ self.event))) & !self.direction
    }
    pub(in crate::platform) fn bytes(self) -> [u8; 8] {
        [
            self.output,
            self.direction,
            self.sense,
            self.both,
            self.event,
            self.enable,
            self.edges,
            self.alternate,
        ]
    }
    pub(in crate::platform) fn decode(
        [
            output,
            direction,
            sense,
            both,
            event,
            enable,
            edges,
            alternate,
        ]: [u8; 8],
    ) -> Self {
        Self {
            output,
            direction,
            sense,
            both,
            event,
            enable,
            edges,
            alternate,
        }
    }
}
pub struct Pl061 {
    registers: Mutex<Registers>,
    irq: Spi,
}
impl Pl061 {
    pub(in crate::platform) fn new(irq: Spi) -> Self {
        Self {
            irq,
            registers: Mutex::default(),
        }
    }
    pub(in crate::platform) fn lock(&self) -> Result<MutexGuard<'_, Registers>, VmmError> {
        self.registers
            .lock()
            .map_err(|_| VmmError::Device("PL061 lock poisoned".into()))
    }
    pub(in crate::platform) fn restore(&self, state: Registers) -> Result<(), VmmError> {
        let mut r = self.lock()?;
        *r = state;
        self.irq.set(r.raw(0) & r.enable != 0)
    }
    pub fn reset(&self) -> Result<(), VmmError> {
        self.restore(Registers::default())
    }
    pub fn trigger_power_button(&self) -> Result<(), VmmError> {
        let mut r = self.lock()?;
        // VirtualMac2,1 macOS guests unmask pin 6 (0x40); retain pin 3 (0x08) for legacy/virt tests.
        let bit = if r.enable & 0x40 != 0 { 0x40 } else { 8 };
        let pin = bit & !r.direction;
        for input in [pin, 0] {
            r.edges |= pin & !r.sense & (r.both | !(input ^ r.event));
            self.irq.set(r.raw(input) & r.enable != 0)?;
        }
        Ok(())
    }
    fn valid(off: u64, len: usize) -> bool {
        off < 4096 && off & 3 == 0 && matches!(len, 1 | 2 | 4)
    }
}
impl MmioHandler for Pl061 {
    fn mmio_read(&self, off: u64, data: &mut [u8]) -> Access {
        if !Self::valid(off, data.len()) {
            return Access::Fault;
        }
        let Ok(r) = self.lock() else {
            return Access::Fault;
        };
        data.fill(0);
        data[0] = match off {
            0..=0x3ff => r.output & r.direction & (off >> 2) as u8,
            0x400 => r.direction,
            0x404 => r.sense,
            0x408 => r.both,
            0x40c => r.event,
            0x410 => r.enable,
            0x414 => r.raw(0),
            0x418 => r.raw(0) & r.enable,
            0x420 => r.alternate,
            0xfe0..=0xffc => [0x61, 0x10, 4, 0, 0xd, 0xf0, 5, 0xb1][((off - 0xfe0) / 4) as usize],
            _ => 0,
        };
        Access::Handled
    }
    fn mmio_write(&self, off: u64, data: &[u8]) -> Access {
        if !Self::valid(off, data.len()) {
            return Access::Fault;
        }
        let Ok(mut r) = self.lock() else {
            return Access::Fault;
        };
        let v = data[0];
        match off {
            0..=0x3ff => {
                let mask = (off >> 2) as u8 & r.direction;
                r.output = (r.output & !mask) | (v & mask);
            }
            0x400 => r.direction = v,
            0x404 => {
                r.sense = v;
                r.edges &= !v;
            }
            0x408 => r.both = v,
            0x40c => r.event = v,
            0x410 => r.enable = v,
            0x41c => r.edges &= !v,
            0x420 => r.alternate = v,
            _ => {}
        }
        if self.irq.set(r.raw(0) & r.enable != 0).is_err() {
            return Access::Fault;
        }
        Access::Handled
    }
}
