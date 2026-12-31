//! Synchronous Apple AES FIFO with two key slots and four independent IVs.
use crate::gic::snapshot::{Reader, Writer};
use crate::platform::{apple::aes_cipher::crypt, vmapple_machine::Spi, vmapple_misc::aligned};
use std::sync::{Arc, Mutex, MutexGuard};
use vmm_contracts::{BusAccessResult as Access, Gpa, GuestMemory, MmioHandler, VmmError};

const INVALID: u32 = 1 << 2;
const FLAG: u32 = 1 << 5;
fn invalid() -> VmmError {
    VmmError::Device("invalid AES command".into())
}

#[derive(Default)]
struct Key {
    bytes: [u8; 32],
    len: u8,
    encrypt: bool,
    cbc: bool,
}
#[derive(Default)]
pub(in crate::platform) struct State {
    keys: [Key; 2],
    iv: [[u8; 16]; 4],
    fifo: [u32; 9],
    used: usize,
    status: u32,
    enable: u32,
    info: u8,
}
fn command_words(h: u32) -> Result<usize, VmmError> {
    Ok(match h >> 28 {
        1 if (h >> 16) & 3 <= 1 => match (h >> 24) & 7 {
            0 => match (h >> 22) & 3 {
                0 => 5,
                1 => 7,
                2 => 9,
                _ => return Err(invalid()),
            },
            1..=3 => 1,
            _ => return Err(invalid()),
        },
        2 => 5,
        5 => 4,
        6 => 2,
        8 => 1,
        _ => return Err(invalid()),
    })
}
impl State {
    fn push(&mut self, word: u32, mem: &dyn GuestMemory) {
        self.fifo[self.used] = word;
        self.used += 1;
        match command_words(self.fifo[0]) {
            Ok(n) if self.used < n => return,
            Ok(_) => {
                if self.execute(mem).is_err() {
                    self.status |= INVALID;
                }
            }
            Err(_) => self.status |= INVALID,
        }
        self.used = 0;
        self.fifo.fill(0);
    }
    fn execute(&mut self, mem: &dyn GuestMemory) -> Result<(), VmmError> {
        let h = self.fifo[0];
        let k = ((h >> 27) & 1) as usize;
        let i = ((h >> 26) & 3) as usize;
        let payload = &self.fifo[1..self.used];
        match h >> 28 {
            1 => {
                let selector = ((h >> 24) & 7) as u8;
                let mut key = Key {
                    encrypt: h & (1 << 20) != 0,
                    cbc: h & (1 << 16) != 0,
                    ..Key::default()
                };
                if selector == 0 {
                    key.len = (payload.len() * 4) as u8;
                    for (dst, w) in key.bytes.as_chunks_mut::<4>().0.iter_mut().zip(payload) {
                        dst.copy_from_slice(&w.to_le_bytes());
                    }
                } else {
                    // Virtual platform test keys, never physical UID material.
                    key.bytes[0] = selector;
                    key.len = 32;
                }
                self.keys[k] = key;
            }
            2 => {
                for (dst, w) in self.iv[i].as_chunks_mut::<4>().0.iter_mut().zip(payload) {
                    dst.copy_from_slice(&w.to_le_bytes());
                }
            }
            5 => {
                let key = &self.keys[k];
                let len = (h & 0xff_ffff) as usize;
                if key.len == 0 || len == 0 || !len.is_multiple_of(16) {
                    return Err(invalid());
                }
                let upper = u64::from(payload[0]);
                let src = Gpa((upper >> 16) << 32 | u64::from(payload[1]));
                let dst = Gpa((upper & 0xffff) << 32 | u64::from(payload[2]));
                let index = ((h >> 25) & 3) as usize;
                let mut iv = self.iv[index];
                let output = mem.pin_range(dst, len)?;
                let mut data = vec![0; len];
                mem.read_gpa(src, &mut data)?;
                crypt(
                    &mut data,
                    &key.bytes[..key.len as usize],
                    key.encrypt,
                    key.cbc,
                    &mut iv,
                );
                output.write_atomic(0, &data)?;
                self.iv[index] = iv;
            }
            6 => mem.write_gpa(
                Gpa((u64::from(h & 0xff) << 32) | u64::from(payload[0])),
                &self.iv[i],
            )?,
            8 => {
                self.info = h as u8;
                if h & (1 << 27) != 0 {
                    self.status |= FLAG;
                }
            }
            _ => return Err(invalid()),
        }
        Ok(())
    }

    pub(in crate::platform) fn save(&self, w: &mut Writer) {
        w.u32(self.status);
        w.u32(self.enable);
        w.u8(self.info);
        for key in &self.keys {
            w.u8(key.len);
            w.u8(u8::from(key.encrypt) | (u8::from(key.cbc) << 1));
            w.bytes(&key.bytes);
        }
        for iv in &self.iv {
            w.bytes(iv);
        }
        w.u8(self.used as u8);
        for word in &self.fifo[..self.used] {
            w.u32(*word);
        }
    }
    pub(in crate::platform) fn decode(r: &mut Reader<'_>) -> Result<Self, VmmError> {
        let bad = || VmmError::VmState("invalid AES state".into());
        let mut st = Self {
            status: r.u32()?,
            enable: r.u32()?,
            info: r.u8()?,
            ..Self::default()
        };
        if st.status & !(FLAG | INVALID) != 0 {
            return Err(bad());
        }
        for key in &mut st.keys {
            key.len = r.u8()?;
            let flags = r.u8()?;
            if !matches!(key.len, 0 | 16 | 24 | 32) || flags > 3 {
                return Err(bad());
            }
            key.encrypt = flags & 1 != 0;
            key.cbc = flags & 2 != 0;
            r.bytes(&mut key.bytes)?;
        }
        for iv in &mut st.iv {
            r.bytes(iv)?;
        }
        st.used = r.u8()? as usize;
        if st.used >= st.fifo.len() {
            return Err(bad());
        }
        for word in &mut st.fifo[..st.used] {
            *word = r.u32()?;
        }
        if st.used != 0 && st.used >= command_words(st.fifo[0]).map_err(|_| bad())? {
            return Err(bad());
        }
        Ok(st)
    }
}

pub struct AppleAes {
    mem: Arc<dyn GuestMemory>,
    irq: Spi,
    state: Mutex<State>,
}
impl AppleAes {
    pub(in crate::platform) fn new(mem: Arc<dyn GuestMemory>, irq: Spi) -> Self {
        Self {
            mem,
            irq,
            state: Mutex::default(),
        }
    }
    pub(in crate::platform) fn lock(&self) -> Result<MutexGuard<'_, State>, VmmError> {
        self.state
            .lock()
            .map_err(|_| VmmError::Device("AES lock poisoned".into()))
    }
    pub(in crate::platform) fn restore(&self, state: State) -> Result<(), VmmError> {
        let mut st = self.lock()?;
        *st = state;
        self.irq.set(st.status & st.enable != 0)
    }
    pub fn reset(&self) -> Result<(), VmmError> {
        self.restore(State::default())
    }
    fn valid(off: u64, len: usize) -> bool {
        len >= 4 && aligned(off, len, 0x4000)
    }
}
impl MmioHandler for AppleAes {
    fn mmio_read(&self, off: u64, data: &mut [u8]) -> Access {
        if !Self::valid(off, data.len()) {
            return Access::Fault;
        }
        let Ok(st) = self.lock() else {
            return Access::Fault;
        };
        for (i, part) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let word = match off + 4 * i as u64 {
                0xc => 0x3f80,
                0x18 => st.status,
                0x1c => st.enable,
                0x24 => 2,
                0x30 => u32::from(st.info),
                _ => 0,
            };
            part.copy_from_slice(&word.to_le_bytes());
        }
        Access::Handled
    }
    fn mmio_write(&self, off: u64, data: &[u8]) -> Access {
        if !Self::valid(off, data.len()) {
            return Access::Fault;
        }
        let Ok(mut st) = self.lock() else {
            return Access::Fault;
        };
        for (i, part) in data.as_chunks::<4>().0.iter().enumerate() {
            let word = u32::from_le_bytes(*part);
            match off + 4 * i as u64 {
                0x18 => st.status &= !word,
                0x1c => st.enable = word,
                0x200 => st.push(word, self.mem.as_ref()),
                _ => {}
            }
        }
        if self.irq.set(st.status & st.enable != 0).is_err() {
            return Access::Fault;
        }
        Access::Handled
    }
}

pub(in crate::platform) struct Reserved;
impl MmioHandler for Reserved {
    fn mmio_read(&self, off: u64, data: &mut [u8]) -> Access {
        data.fill(0);
        self.mmio_write(off, data)
    }
    fn mmio_write(&self, off: u64, data: &[u8]) -> Access {
        if AppleAes::valid(off, data.len()) {
            Access::Handled
        } else {
            Access::Fault
        }
    }
}
