//! H4 byte stream to per-endpoint USB packet queues.
#![deny(unsafe_code)]

use super::BtBackend;
use crate::usb::{UsbError, UsbResult};
use std::collections::VecDeque;

pub const LIMIT: usize = 128 * 1024;
pub const ACL: u8 = 2;
pub const SCO: u8 = 3;
pub const EVENT: u8 = 4;
pub const SIZES: [usize; 6] = [0, 9, 17, 25, 33, 49];
pub const CLOCK_MASK: u32 = (1 << 28) - 1;
const READ_CLOCK: u16 = 0x1407;
const LE_SET_ADV_PARAMETERS: u16 = 0x2006;
const INVALID_PARAMETERS: u8 = 0x12;
const UNKNOWN_CONNECTION: u8 = 0x02;
const UNSUPPORTED_VALUE: u8 = 0x11;

#[derive(Default)]
pub struct H4 {
    pub address: u8,
    pub config: u8,
    pub alt: u8,
    pub input: Vec<u8>,
    pub discard_sco: bool,
    pub acl_out: Vec<u8>,
    pub sco_out: Vec<u8>,
    pub queues: [VecDeque<Packet>; 3],
    pub held: usize,
    pub events_queued: u64,
    pub events_read: u64,
    pub clock: u32,
}
pub struct Packet {
    pub data: Vec<u8>,
    pub sent: usize,
    pub after: u64,
}
pub fn length(kind: u8, b: &[u8]) -> Option<usize> {
    match kind {
        ACL => Some(4 + usize::from(u16::from_le_bytes([*b.get(2)?, *b.get(3)?]))),
        SCO => Some(3 + *b.get(2)? as usize),
        EVENT => Some(2 + *b.get(1)? as usize),
        _ => None,
    }
}
fn send(b: &dyn BtBackend, kind: u8, bytes: &[u8]) -> UsbResult<()> {
    let mut packet = Vec::with_capacity(1 + bytes.len());
    packet.push(kind);
    packet.extend_from_slice(bytes);
    b.write(&packet).map_err(|_| UsbError::Transaction)
}

// Core Vol 4 Part E §7.8.5. Keep the host's choice within the overlap.
fn advertising_parameters(p: &mut [u8]) -> Result<(), u8> {
    if p.len() != 15 {
        return Err(INVALID_PARAMETERS);
    }
    let kind = p[4];
    let directed = matches!(kind, 1 | 4);
    if kind > 4
        || p[5] > 3
        || ((directed || p[5] >= 2) && p[6] > 1)
        || !(1..=7).contains(&p[13])
        || (!directed && p[14] > 3)
    {
        return Err(INVALID_PARAMETERS);
    }
    if kind != 1 {
        let min = u16::from_le_bytes([p[0], p[1]]);
        let max = u16::from_le_bytes([p[2], p[3]]);
        if min > max {
            return Err(INVALID_PARAMETERS);
        }
        if max < 0x20 || min > 0x4000 {
            return Err(UNSUPPORTED_VALUE);
        }
        p[..2].copy_from_slice(&min.max(0x20).to_le_bytes());
        p[2..4].copy_from_slice(&max.min(0x4000).to_le_bytes());
    }
    Ok(())
}

impl H4 {
    // EP0 has already checked the header and declared parameter length.
    pub fn command(&mut self, b: &dyn BtBackend, data: &[u8]) -> UsbResult<()> {
        let opcode = u16::from_le_bytes([data[0], data[1]]);
        match opcode {
            READ_CLOCK => {
                let params = &data[3..];
                let status = match params {
                    [_, _, 0] => 0,
                    [_, _, 1] => UNKNOWN_CONNECTION,
                    _ => INVALID_PARAMETERS,
                };
                let mut result = [0; 8];
                if let Some(handle) = params.get(..2) {
                    result[..2].copy_from_slice(handle);
                }
                // One deterministic Bluetooth tick per accepted local read.
                let next = (self.clock + 1) & CLOCK_MASK;
                if status == 0 {
                    result[2..6].copy_from_slice(&next.to_le_bytes());
                }
                self.complete(opcode, status, &result)?;
                if status == 0 {
                    self.clock = next;
                }
                Ok(())
            }
            LE_SET_ADV_PARAMETERS => {
                let mut cmd = data.to_vec();
                match advertising_parameters(&mut cmd[3..]) {
                    Ok(()) => send(b, 1, &cmd),
                    Err(status) => self.complete(opcode, status, &[]),
                }
            }
            _ => send(b, 1, data),
        }
    }
    fn complete(&mut self, opcode: u16, status: u8, result: &[u8]) -> UsbResult<()> {
        let [lo, hi] = opcode.to_le_bytes();
        let mut event = vec![0x0e, 4 + result.len() as u8, 1, lo, hi, status];
        event.extend_from_slice(result);
        if self.held + self.input.len() + event.len() > LIMIT {
            return Err(UsbError::Nak);
        }
        self.enqueue(EVENT, event)
    }
    fn enqueue(&mut self, kind: u8, mut data: Vec<u8>) -> UsbResult<()> {
        if kind == EVENT {
            self.events_queued = self
                .events_queued
                .checked_add(1)
                .ok_or(UsbError::Transaction)?;
            // Supported Commands octet 15 bit 7 is Read Clock. Bit 5 is RSSI.
            if let [0x0e, 68, _, 0x02, 0x10, 0, commands @ ..] = data.as_mut_slice() {
                commands[15] |= 1 << 7;
            }
        }
        self.held += data.len();
        self.queues[(kind - ACL) as usize].push_back(Packet {
            data,
            sent: 0,
            after: if kind == ACL { self.events_queued } else { 0 },
        });
        Ok(())
    }
    pub fn change_alt(&mut self, alt: u8) {
        self.alt = alt;
        for p in self.queues[1].drain(..) {
            self.held -= p.data.len()
        }
        self.sco_out.clear();
        // Keep framing until the tail of a partially read old SCO packet arrives.
        self.discard_sco = self.input.first() == Some(&SCO);
    }
    pub fn output(&mut self, b: &dyn BtBackend, kind: u8, data: &[u8]) -> UsbResult<usize> {
        let (out, max) = if kind == ACL {
            (&mut self.acl_out, 65539)
        } else {
            (&mut self.sco_out, 258)
        };
        if data.len() > max {
            out.clear();
            return Err(UsbError::Stall);
        }
        out.extend_from_slice(data);
        let mut at = 0;
        while let Some(n) = length(kind, &out[at..]) {
            if n > out.len() - at {
                break;
            }
            if let Err(e) = send(b, kind, &out[at..at + n]) {
                out.clear();
                return Err(e);
            }
            at += n;
        }
        out.drain(..at);
        Ok(data.len())
    }
    fn feed(&mut self, bytes: &[u8]) -> UsbResult<()> {
        self.input.extend_from_slice(bytes);
        let mut at = 0;
        while let Some(&kind) = self.input.get(at) {
            if !(ACL..=EVENT).contains(&kind) {
                self.input.clear();
                return Err(UsbError::Transaction);
            }
            let data = &self.input[at + 1..];
            let Some(n) = length(kind, data) else { break };
            if data.len() < n {
                break;
            }
            at += n + 1;
            if kind == SCO && self.discard_sco {
                self.discard_sco = false;
                continue;
            }
            if let Err(e) = self.enqueue(kind, data[..n].to_vec()) {
                self.input.clear();
                return Err(e);
            }
        }
        self.input.drain(..at);
        Ok(())
    }
    fn pull(&mut self, b: &dyn BtBackend) -> UsbResult<()> {
        let mut chunk = [0; 1024];
        for _ in 0..128 {
            let room = (LIMIT - self.held - self.input.len()).min(chunk.len());
            if room == 0 {
                break;
            }
            let n = b
                .read(&mut chunk[..room])
                .map_err(|_| UsbError::Transaction)?;
            if n == 0 {
                break;
            }
            if n > room {
                return Err(UsbError::Transaction);
            }
            self.feed(&chunk[..n])?;
        }
        Ok(())
    }
    pub fn receive(&mut self, b: &dyn BtBackend, kind: u8, data: &mut [u8]) -> UsbResult<usize> {
        self.pull(b)?;
        let q = &mut self.queues[(kind - ACL) as usize];
        let Some(packet) = q.front_mut().filter(|p| p.after <= self.events_read) else {
            return if kind == SCO {
                Ok(0)
            } else {
                Err(UsbError::Nak)
            };
        };
        let cap = if kind == SCO {
            SIZES[self.alt as usize]
        } else {
            data.len()
        };
        let n = cap.min(data.len()).min(packet.data.len() - packet.sent);
        data[..n].copy_from_slice(&packet.data[packet.sent..packet.sent + n]);
        packet.sent += n;
        if packet.sent == packet.data.len() {
            self.held -= packet.data.len();
            q.pop_front();
            if kind == EVENT {
                self.events_read += 1
            }
        }
        Ok(n)
    }
}
