//! AppleSMC byte ports, relative to 0x300.
mod keys;
mod state;
use super::state::{bad_state, handled, lock};
pub use keys::Osk;
use std::sync::Mutex;
use vmm_contracts::{BusAccessResult as Bus, IoPortHandler, VmmError};

pub const BASE: u16 = 0x300;
const READ: u8 = 0x10;
const INDEX: u8 = 0x12;
const READY: u8 = 5;

#[derive(Clone, Copy, Default)]
struct Protocol {
    cmd: u8,
    status: u8,
    error: u8,
    input: [u8; 4],
    used: u8,
    cursor: u8,
    last_source: u8,
    last_index: u8,
}

impl Protocol {
    fn command(&mut self, cmd: u8) {
        // Rejected commands restart input but preserve the previous valid command latch.
        self.used = 0;
        self.input = [0; 4];
        self.cursor = 0;
        if !matches!(cmd, READ | INDEX) {
            self.status = 8;
            self.error = 0x82;
        } else if !matches!(self.status, 0 | 8) {
            self.status = 8;
            self.error = 0x80;
        } else {
            self.cmd = cmd;
            self.status = 0x0c;
        }
    }
    fn source(&self) -> Option<u8> {
        match self.cmd {
            READ => keys::NAMES
                .iter()
                .position(|k| k == &self.input)
                .map(|i| i as u8),
            INDEX => match u32::from_be_bytes(self.input) {
                i @ 0..=3 => Some(6 + i as u8),
                _ => None,
            },
            _ => None,
        }
    }
    fn invalid_data(&mut self) {
        self.status = 0;
        self.error = 0x81;
    }
    fn data(&mut self, byte: u8) {
        if self.cmd == 0 {
            self.invalid_data();
            return;
        }
        if self.status == 0 || self.status == READY {
            return;
        }
        if self.used < 4 {
            self.input[usize::from(self.used)] = byte;
            self.used += 1;
            self.status = 4;
            if self.used < 4 || self.cmd == READ {
                return;
            }
        }
        // READ consumes a fifth byte, but the definition determines the response length.
        if self.source().is_some() {
            self.status = READY;
            self.error = 0;
        } else {
            self.status = 0;
            self.error = if self.cmd == INDEX { 0xb8 } else { 0x84 };
        }
    }
    fn next(&mut self, osk: &Osk) -> Result<u8, VmmError> {
        if self.cmd == 0 {
            self.invalid_data();
        }
        if self.status == READY {
            let source = self.source().ok_or_else(bad_state)?;
            let bytes = osk.response(source).ok_or_else(bad_state)?;
            self.last_source = source;
            self.last_index = self.cursor;
            self.cursor += 1;
            if usize::from(self.cursor) == bytes.len() {
                self.status = 0;
            }
        }
        osk.response(self.last_source)
            .and_then(|b| b.get(usize::from(self.last_index)))
            .copied()
            .ok_or_else(bad_state)
    }
}

pub struct AppleSmc {
    osk: Osk,
    state: Mutex<(bool, Protocol)>,
}
impl AppleSmc {
    pub fn new(osk: Osk) -> Self {
        Self {
            osk,
            state: Mutex::new((
                false,
                Protocol {
                    last_source: 10,
                    ..Protocol::default()
                },
            )),
        }
    }
    fn access(&self, f: impl FnOnce(&mut Protocol) -> Result<(), VmmError>) -> Bus {
        let Ok(mut s) = lock(&self.state) else {
            return Bus::Fault;
        };
        if s.0 {
            return Bus::Fault;
        }
        handled(f(&mut s.1))
    }
}
impl IoPortHandler for AppleSmc {
    fn io_read(&self, offset: u16, data: &mut [u8]) -> Bus {
        let [byte] = data else {
            return Bus::Unmapped;
        };
        match offset {
            0 => self.access(|s| {
                *byte = s.next(&self.osk)?;
                Ok(())
            }),
            4 | 0x1e => self.access(|s| {
                *byte = if offset == 4 { s.status } else { s.error };
                Ok(())
            }),
            _ => Bus::Unmapped,
        }
    }
    fn io_write(&self, offset: u16, data: &[u8]) -> Bus {
        let &[byte] = data else {
            return Bus::Unmapped;
        };
        match offset {
            0 | 4 => self.access(|s| {
                if offset == 4 {
                    s.command(byte)
                } else {
                    s.data(byte)
                }
                Ok(())
            }),
            0x1e => Bus::Handled,
            _ => Bus::Unmapped,
        }
    }
}
