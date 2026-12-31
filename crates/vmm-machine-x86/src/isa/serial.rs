use super::*;

const RDI: u8 = 4;
const THRI: u8 = 2;
const NO_INT: u8 = 1;
const LOOP: u8 = 16;
const OUT2: u8 = 8;

impl Registers {
    // The previously unused THR byte in the v1 image stores the THRE latch.
    fn reason(&self) -> u8 {
        if self.uart[1] & 1 != 0 && !self.rx.is_empty() {
            RDI
        } else if self.uart[1] & 2 != 0 && self.uart[0] != 0 {
            THRI
        } else {
            NO_INT
        }
    }
    pub(super) fn asserted(&self) -> bool {
        self.uart[4] & OUT2 != 0 && self.reason() != NO_INT
    }
    pub(super) fn serial_read(&mut self, i: usize) -> u8 {
        let mcr = self.uart[4];
        match i {
            0 | 1 if self.uart[3] & 128 != 0 => self.divisor[i],
            0 => self.rx.pop_front().unwrap_or_default(),
            2 => {
                let reason = self.reason();
                if reason == THRI {
                    self.uart[0] = 0;
                }
                reason | if self.uart[2] & 1 != 0 { 0xc0 } else { 0 }
            }
            5 => 0x60 | u8::from(!self.rx.is_empty()),
            6 if mcr & LOOP != 0 => ((mcr & 2) << 3) | ((mcr & 1) << 5) | ((mcr & 12) << 4),
            6 => 0xb0,
            _ => self.uart[i],
        }
    }
    pub(super) fn serial_write(&mut self, i: usize, v: u8, tx: &Console) -> Access {
        match i {
            0 | 1 if self.uart[3] & 128 != 0 => self.divisor[i] = v,
            0 => {
                if self.uart[4] & LOOP != 0 {
                    if self.rx.len() == RX_LIMIT {
                        return Access::Fault;
                    }
                    self.rx.push_back(v);
                } else if tx.io_write(0, &[v]) != Access::Handled {
                    return Access::Fault;
                }
                self.uart[0] = 1;
            }
            1 => {
                if v & 2 == 0 || self.uart[1] & 2 == 0 {
                    self.uart[0] = (v >> 1) & 1;
                }
                self.uart[1] = v & 15;
            }
            2 => {
                if v & 2 != 0 {
                    self.rx.clear();
                }
                self.uart[2] = v & !6;
            }
            4 => self.uart[4] = v & 31,
            3 | 7 => self.uart[i] = v,
            _ => {}
        }
        Access::Handled
    }
}
