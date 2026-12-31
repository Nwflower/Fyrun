//! Fixed-priority cascaded 8259A pair. Line inputs are logical assertions.
use crate::irq::Interrupts;
use std::sync::Arc;
use vmm_contracts::{BusAccessResult as Access, IoPortHandler};

#[derive(Clone, Copy, Default)]
pub(crate) struct Pic {
    base: u8,
    mask: u8,
    irr: u8,
    isr: u8,
    step: u8,
    icw1: u8,
    auto: u8,
    read_isr: u8,
}
impl Pic {
    pub fn new(base: u8) -> Self {
        Self {
            base,
            mask: 255,
            ..Default::default()
        }
    }
    fn pending(self) -> Option<u8> {
        let irq = (self.irr & !self.mask).trailing_zeros();
        (irq < self.isr.trailing_zeros()).then_some(irq as u8)
    }
    fn accept(&mut self, irq: u8) -> u8 {
        self.irr &= !(1 << irq);
        if self.auto == 0 {
            self.isr |= 1 << irq
        }
        self.base | irq
    }
    fn read(self, port: u16) -> u8 {
        if port == 1 {
            self.mask
        } else if self.read_isr != 0 {
            self.isr
        } else {
            self.irr
        }
    }
    fn write(&mut self, port: u16, v: u8) {
        if port == 0 {
            if v & 0x10 != 0 {
                *self = Self {
                    step: 2,
                    icw1: v,
                    ..Default::default()
                }
            } else if v & 8 != 0 {
                if v & 2 != 0 {
                    self.read_isr = v & 1
                }
            } else if v & 0x20 != 0 {
                let irq = if v & 0x40 != 0 {
                    v & 7
                } else {
                    self.isr.trailing_zeros() as u8
                };
                if irq < 8 {
                    self.isr &= !(1 << irq)
                }
            }
        } else {
            match self.step {
                2 => {
                    self.base = v & 0xf8;
                    self.step = if self.icw1 & 2 == 0 {
                        3
                    } else {
                        4 * (self.icw1 & 1)
                    }
                }
                3 => self.step = 4 * (self.icw1 & 1),
                4 => {
                    self.auto = (v >> 1) & 1;
                    self.step = 0
                }
                _ => self.mask = v,
            }
        }
    }
    pub fn bytes(self) -> [u8; 8] {
        [
            self.base,
            self.mask,
            self.irr,
            self.isr,
            self.step,
            self.icw1,
            self.auto,
            self.read_isr,
        ]
    }
    pub fn decode([base, mask, irr, isr, step, icw1, auto, read_isr]: [u8; 8]) -> Option<Self> {
        (base & 7 == 0 && matches!(step, 0 | 2..=4) && auto <= 1 && read_isr <= 1).then_some(Self {
            base,
            mask,
            irr,
            isr,
            step,
            icw1,
            auto,
            read_isr,
        })
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Pair(pub [Pic; 2]);
impl Pair {
    pub fn edge(&mut self, pin: usize) {
        if pin < 16 && pin != 2 {
            self.0[pin / 8].irr |= 1 << (pin % 8)
        }
    }
    pub fn pending(&mut self) -> bool {
        self.0[0].irr = (self.0[0].irr & !4) | if self.0[1].pending().is_some() { 4 } else { 0 };
        self.0[0].pending().is_some()
    }
    pub fn take(&mut self) -> Option<u8> {
        self.pending();
        let irq = self.0[0].pending()?;
        let vector = self.0[0].accept(irq);
        if irq == 2 {
            let slave = self.0[1].pending()?;
            Some(self.0[1].accept(slave))
        } else {
            Some(vector)
        }
    }
}
pub(crate) struct Ports(pub Arc<Interrupts>, pub usize);
impl IoPortHandler for Ports {
    fn io_read(&self, o: u16, d: &mut [u8]) -> Access {
        let [byte] = d else { return Access::Fault };
        self.0.pic_access(|pair| {
            pair.pending();
            *byte = pair.0[self.1].read(o)
        })
    }
    fn io_write(&self, o: u16, d: &[u8]) -> Access {
        let &[byte] = d else { return Access::Fault };
        self.0.pic_access(|pair| pair.0[self.1].write(o, byte))
    }
}
