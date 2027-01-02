//! ICH9 D27:F0. HD Audio 1.0a §§3,7, one output stream (SD0), fixed
//! 256-entry command rings and a single codec on SDATA_IN0.
#![deny(unsafe_code)]
mod codec;
mod dma;
mod playback;
mod snapshot;
#[cfg(test)]
mod tests;

use super::{
    VirtualClock,
    state::{handled, lock},
};
use codec::Codec;
use fyrun_types::{
    AudioBackend, BusAccessResult as Access, GuestMemory, IrqSink, MmioHandler, VmmError,
};
use playback::Playback;
use std::sync::{Arc, Mutex};

type Result<T> = std::result::Result<T, VmmError>;
pub const BAR_SIZE: u64 = 0x4000;
const RUN: u8 = 2;
const BCIS: u8 = 4;
const DESE: u8 = 16;
const SD: usize = 0x80;
const STS: usize = SD + 3;
const CIE: u32 = 1 << 30;
const GIE: u32 = 1 << 31;

pub struct HdaController {
    mem: Arc<dyn GuestMemory>,
    irq: Arc<dyn IrqSink>,
    gsi: u32,
    clock: Arc<dyn VirtualClock>,
    state: Mutex<State>,
    output: Playback,
}

#[derive(Default)]
struct Cursor {
    index: u8,
    offset: u32,
    frames: u64,
    start: u64,
}
struct State {
    command: u16,
    bar: u64,
    line: u8,
    regs: [u8; 0xa0],
    codec: Codec,
    cursor: Cursor,
    responses: u8,
    epoch: u64,
    asserted: bool,
    paused: bool,
}
impl Default for State {
    fn default() -> Self {
        let mut regs = [0; 0xa0];
        regs[..8].copy_from_slice(&[1, 0x10, 0, 1, 60, 0, 29, 0]);
        regs[0x4e] = 0x42;
        regs[0x5e] = 0x42;
        regs[0x5a] = 1;
        regs[SD + 16] = 0xff;
        Self {
            command: 0,
            bar: 0,
            line: 0,
            regs,
            codec: Codec::default(),
            cursor: Cursor::default(),
            responses: 0,
            epoch: 0,
            asserted: false,
            paused: false,
        }
    }
}

// Writable bits, excluding pointer resets, acknowledgements and immediate commands.
fn mask(off: usize) -> u8 {
    match off {
        8 | 9 | 12 | 0x20 | 0x34 => 1,
        0x23 => 0xc0,
        0x40 | 0x50 | 0x98 => 0x80,
        0x70 => 0x81,
        0x41..=0x48
        | 0x51..=0x57
        | 0x5a
        | 0x60..=0x63
        | 0x71..=0x77
        | 0x88..=0x8c
        | 0x92..=0x93
        | 0x99..=0x9f => 0xff,
        0x4c => 3,
        0x5c => 7,
        0x80 => 0x1f,
        0x82 => 0xf4,
        _ => 0,
    }
}

impl State {
    fn read32(&self, off: usize) -> u32 {
        u32::from_le_bytes(std::array::from_fn(|i| self.regs[off + i]))
    }
    fn base(&self, off: usize) -> u64 {
        u64::from(self.read32(off) & !127) | (u64::from(self.read32(off + 4)) << 32)
    }
    fn put(&mut self, off: usize, value: u32) {
        self.regs[off..off + 4].copy_from_slice(&value.to_le_bytes());
    }
    fn interrupt(&self) -> u32 {
        let mut pending = u32::from(self.regs[STS] & self.regs[SD] & 0x1c != 0);
        if self.regs[0x5d] & self.regs[0x5c] & 5 != 0
            || self.regs[0x4d] & self.regs[0x4c] & 1 != 0
            || self.regs[14] & self.regs[12] != 0
        {
            pending |= CIE;
        }
        if pending & self.read32(0x20) != 0 {
            pending |= GIE;
        }
        pending
    }
    fn update_irq(&mut self, h: &HdaController) -> Result<()> {
        let high = self.interrupt() & self.read32(0x20) & GIE != 0 && self.command & 0x400 == 0;
        if high != self.asserted {
            h.irq.set_gsi_level(h.gsi, high)?;
            self.asserted = high;
        }
        Ok(())
    }
    fn write(&mut self, h: &HdaController, off: usize, data: &[u8]) -> Result<()> {
        let running = self.regs[SD] & RUN != 0;
        let active = self.regs[8] & 1 != 0;
        let mut immediate = false;
        for (i, v) in data.iter().copied().enumerate() {
            let p = off + i;
            if p >= self.regs.len() || (!active && p != 8) {
                continue;
            }
            match p {
                14 | 0x4d | 0x5d | STS => self.regs[p] &= !(v & if p == STS { 0x1c } else { 0xff }),
                0x4b => {
                    self.regs[p] = v & 0x80;
                    if v & 0x80 != 0 {
                        self.regs[0x4a] = 0;
                    }
                }
                0x59 if v & 0x80 != 0 => {
                    self.regs[0x58] = 0;
                    self.responses = 0;
                }
                0x68 => {
                    self.regs[p] &= !(v & 2);
                    immediate = v & 1 != 0;
                }
                0x88..=0x9f if running => {}
                _ => {
                    let m = mask(p);
                    self.regs[p] = (self.regs[p] & !m) | (v & m);
                }
            }
        }
        if self.regs[8] & 1 == 0 {
            if active {
                self.regs = Self::default().regs;
                self.cursor = Cursor::default();
                self.codec = Codec::default();
                self.responses = 0;
                h.output.reset(false);
            }
            return self.update_irq(h);
        }
        if !active {
            self.epoch = h.clock.now_ns();
            self.regs[14] = 1;
        }
        if immediate && self.regs[0x4c] & RUN == 0 {
            let reply = self.codec.verb(self.read32(0x60));
            self.put(0x64, reply);
            self.regs[0x68] = 2;
        }
        if self.regs[SD] & 1 != 0 {
            self.regs[SD..].copy_from_slice(&Self::default().regs[SD..]);
            self.regs[SD] = 1;
            self.cursor = Cursor::default();
            h.output.reset(false);
        } else if running != (self.regs[SD] & RUN != 0) {
            if running {
                self.regs[STS] &= !0x20;
                if self.cursor.frames > 0 {
                    eprintln!(
                        "HDA DMA: {} frames in {} ms",
                        self.cursor.frames,
                        h.clock.now_ns().saturating_sub(self.cursor.start) / 1_000_000
                    );
                }
            } else {
                self.cursor.start = h.clock.now_ns();
                self.cursor.frames = 0;
                self.regs[STS] |= 0x20;
            }
        }
        self.commands(h.mem.as_ref());
        self.update_irq(h)
    }
}
impl HdaController {
    pub fn new(
        mem: Arc<dyn GuestMemory>,
        irq: Arc<dyn IrqSink>,
        gsi: u32,
        clock: Arc<dyn VirtualClock>,
        backend: Option<Arc<dyn AudioBackend>>,
    ) -> Result<Self> {
        Ok(Self {
            mem,
            irq,
            gsi,
            clock,
            state: Mutex::default(),
            output: Playback::new(backend)?,
        })
    }
    pub fn config_read(&self, off: u16, width: u8) -> Result<u32> {
        let s = lock(&self.state)?;
        let (shift, mask) = pci_field(off, width)?;
        let word = match off & !3 {
            0 => 0x293e_8086,
            4 => u32::from(s.command) | (u32::from(s.asserted) << 19),
            8 => 0x0403_0003,
            16 => s.bar as u32 | 4,
            20 => (s.bar >> 32) as u32,
            0x2c => 0x293e_8086,
            0x3c => 0x100 | u32::from(s.line),
            _ => 0,
        };
        Ok((word & mask) >> shift)
    }
    pub fn config_write(&self, off: u16, width: u8, value: u32) -> Result<()> {
        let mut s = lock(&self.state)?;
        let (shift, mask) = pci_field(off, width)?;
        let merge = |old: u32| (old & !mask) | ((value << shift) & mask);
        match off & !3 {
            4 => {
                s.command = merge(s.command.into()) as u16 & 0x406;
                s.commands(self.mem.as_ref());
                s.update_irq(self)?;
            }
            16 => s.bar = (s.bar & !0xffff_ffff) | u64::from(merge(s.bar as u32)) & !(BAR_SIZE - 1),
            20 => s.bar = u64::from(s.bar as u32) | (u64::from(merge((s.bar >> 32) as u32)) << 32),
            0x3c => s.line = merge(s.line.into()) as u8,
            _ => {}
        }
        Ok(())
    }
}

fn pci_field(off: u16, width: u8) -> Result<(u32, u32)> {
    if !matches!(width, 1 | 2 | 4) || !off.is_multiple_of(u16::from(width)) || off >= 4096 {
        return Err(VmmError::Device("invalid HDA config access".into()));
    }
    let shift = u32::from(off & 3) * 8;
    Ok((shift, (u32::MAX >> (32 - width * 8)) << shift))
}

fn valid(off: u64, n: usize) -> bool {
    matches!(n, 1 | 2 | 4 | 8) && off <= BAR_SIZE - n as u64
}
impl MmioHandler for HdaController {
    fn mmio_read(&self, off: u64, data: &mut [u8]) -> Access {
        if !valid(off, data.len()) {
            return Access::Fault;
        }
        let Ok(s) = lock(&self.state) else {
            return Access::Fault;
        };
        let mut regs = s.regs;
        regs[0x24..0x28].copy_from_slice(&s.interrupt().to_le_bytes());
        if regs[8] & 1 != 0 {
            let ns = self.clock.now_ns().wrapping_sub(s.epoch);
            let ticks = (u128::from(ns) * 24 / 1000) as u32;
            regs[0x30..0x34].copy_from_slice(&ticks.to_le_bytes());
        }
        for (i, b) in data.iter_mut().enumerate() {
            let p = off as usize + i;
            let p = match p {
                0x2030..=0x2033 | 0x2084..=0x2087 => p - 0x2000,
                _ => p,
            };
            *b = regs.get(p).copied().unwrap_or(0);
        }
        Access::Handled
    }
    fn mmio_write(&self, off: u64, data: &[u8]) -> Access {
        if !valid(off, data.len()) {
            return Access::Fault;
        }
        handled(lock(&self.state).and_then(|mut s| s.write(self, off as usize, data)))
    }
}
