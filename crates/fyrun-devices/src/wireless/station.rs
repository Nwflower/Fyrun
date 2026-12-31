//! Station messages. Request fields (including keys) borrow the erased DMA buffer.
use super::{
    Result,
    wire::{Reader, Writer, check, invalid},
};

#[derive(PartialEq, Eq)]
pub enum Request<'a> {
    Scan(&'a [u8]),
    ScanStop,
    Join {
        ssid: &'a [u8],
        bssid: [u8; 6],
        security: u8,
        key_kind: u8,
        key: &'a [u8],
    },
    Leave,
    Power(u32),
    Address([u8; 6]),
}
impl<'a> Request<'a> {
    pub fn decode(bytes: &'a [u8]) -> Result<(u32, Self)> {
        let (kind, id, mut r) = Reader::header(bytes, 124)?;
        let request = match kind {
            1 => {
                let ssid = r.take(32)?;
                Self::Scan(ssid.get(..r.u32()? as usize).ok_or_else(invalid)?)
            }
            2 => Self::ScanStop,
            3 => {
                let name = r.take(32)?;
                let bssid = r.bytes()?;
                let n = r.byte()? as usize;
                let security = r.byte()?;
                let key_kind = r.byte()?;
                let len = r.byte()? as usize;
                r.zero(2)?;
                let keys = r.take(64)?;
                check((1..=32).contains(&n) && security <= 2 && key_kind <= 2 && len <= 64)?;
                Self::Join {
                    ssid: &name[..n],
                    bssid,
                    security,
                    key_kind,
                    key: &keys[..len],
                }
            }
            4 => Self::Leave,
            5 => {
                let on = r.u32()?;
                check(on <= 3)?;
                Self::Power(on)
            }
            6 => {
                let addr = r.bytes()?;
                r.zero(2)?;
                Self::Address(addr)
            }
            _ => return Err(invalid()),
        };
        r.end()?;
        Ok((id, request))
    }
    pub fn encode(&self, id: u32) -> Result<Vec<u8>> {
        let mut w = Writer::default();
        let kind = match self {
            Self::Scan(name) => {
                check(name.len() <= 32)?;
                w.put(name);
                w.0.resize(32, 0);
                w.u32(name.len() as u32);
                1
            }
            Self::ScanStop => 2,
            Self::Join {
                ssid,
                bssid,
                security,
                key_kind,
                key,
            } => {
                check(
                    (1..=32).contains(&ssid.len())
                        && key.len() <= 64
                        && *security <= 2
                        && *key_kind <= 2,
                )?;
                w.put(ssid);
                w.0.resize(32, 0);
                w.put(bssid);
                w.put([
                    ssid.len() as u8,
                    *security,
                    *key_kind,
                    key.len() as u8,
                    0,
                    0,
                ]);
                // Write the key only into the caller-owned final encoding.
                w.0.resize(108, 0);
                let mut bytes = w.record(3, id);
                bytes[60..60 + key.len()].copy_from_slice(key);
                return Ok(bytes);
            }
            Self::Leave => 4,
            Self::Power(on) => {
                check(*on <= 3)?;
                w.u32(*on);
                5
            }
            Self::Address(addr) => {
                w.put(addr);
                w.u16(0);
                6
            }
        };
        Ok(w.record(kind, id))
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Network {
    pub ssid: Vec<u8>,
    pub bssid: [u8; 6],
    pub band: u8,
    pub channel: u8,
    pub center: u8,
    pub width: u16,
    pub signal: i16,
    pub noise: i16,
    pub beacon_interval: u16,
    pub capability: u16,
    pub elements: Vec<u8>,
}
impl Network {
    fn put(&self, w: &mut Writer) -> Result<()> {
        check(self.ssid.len() <= 32 && self.elements.len() <= 2048)?;
        w.put(&self.ssid);
        w.put(&[0; 32][self.ssid.len()..]);
        w.put(self.bssid);
        w.put([self.ssid.len() as u8, self.band, self.channel, self.center]);
        for v in [
            self.width,
            self.signal as u16,
            self.noise as u16,
            self.beacon_interval,
            self.capability,
        ] {
            w.u16(v)
        }
        w.u32(self.elements.len() as u32);
        w.u64(0);
        Ok(())
    }
    fn get(r: &mut Reader<'_>, suffix: usize) -> Result<Self> {
        let ssid = r.take(32)?;
        let bssid = r.bytes()?;
        let ssid = ssid.get(..r.byte()? as usize).ok_or_else(invalid)?.to_vec();
        let mut n = Self {
            ssid,
            bssid,
            band: r.byte()?,
            channel: r.byte()?,
            center: r.byte()?,
            width: r.u16()?,
            signal: r.u16()? as i16,
            noise: r.u16()? as i16,
            beacon_interval: r.u16()?,
            capability: r.u16()?,
            elements: Vec::new(),
        };
        let len = r.u32()? as usize;
        r.zero(8)?;
        check(len <= 2048 && r.0.len() == suffix + len)?;
        n.elements = r.0[suffix..].to_vec();
        r.0 = &r.0[..suffix];
        Ok(n)
    }
}
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Quality {
    pub transmit_kbps: u32,
    pub receive_kbps: u32,
    pub signal: i16,
    pub noise: i16,
    pub width: u16,
    pub phy: u8,
    pub mcs: u8,
    pub streams: u8,
    pub short_guard: bool,
}
impl Quality {
    fn put(&self, w: &mut Writer) {
        w.u32(self.transmit_kbps);
        w.u32(self.receive_kbps);
        w.u16(self.signal as u16);
        w.u16(self.noise as u16);
        w.u16(self.width);
        w.put([
            self.phy,
            self.mcs,
            self.streams,
            self.short_guard as u8,
            0,
            0,
        ])
    }
    fn get(r: &mut Reader<'_>) -> Result<Self> {
        let q = Self {
            transmit_kbps: r.u32()?,
            receive_kbps: r.u32()?,
            signal: r.u16()? as i16,
            noise: r.u16()? as i16,
            width: r.u16()?,
            phy: r.byte()?,
            mcs: r.byte()?,
            streams: r.byte()?,
            short_guard: match r.byte()? {
                0 => false,
                1 => true,
                _ => return Err(invalid()),
            },
        };
        r.zero(2)?;
        Ok(q)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Network(Network),
    ScanDone { status: u32, count: u32 },
    JoinFailed(u32),
    LinkUp(Network, Quality),
    LinkDown(u32),
    Quality(Quality),
    Ready,
}
impl Event {
    pub fn encode(&self, id: u32) -> Result<Vec<u8>> {
        let mut w = Writer::default();
        let kind = match self {
            Self::Network(n) => {
                n.put(&mut w)?;
                w.put(&n.elements);
                1
            }
            Self::ScanDone { status, count } => {
                check(*status <= 1)?;
                w.u32(*status);
                w.u32(*count);
                2
            }
            Self::JoinFailed(reason) => {
                check(*reason <= 5)?;
                w.u32(*reason);
                3
            }
            Self::LinkUp(n, q) => {
                w.u32(1);
                w.u32(0);
                n.put(&mut w)?;
                q.put(&mut w);
                w.put(&n.elements);
                4
            }
            Self::LinkDown(reason) => {
                check(*reason <= 2)?;
                w.u32(0);
                w.u32(*reason);
                w.put([0; 84]);
                4
            }
            Self::Quality(q) => {
                q.put(&mut w);
                5
            }
            Self::Ready => 6,
        };
        Ok(w.record(kind, id))
    }
    pub fn decode(bytes: &[u8]) -> Result<(u32, Self)> {
        let (kind, id, mut r) = Reader::header(bytes, 2156)?;
        let event = match kind {
            1 => Self::Network(Network::get(&mut r, 0)?),
            2 => {
                let status = r.u32()?;
                check(status <= 1)?;
                Self::ScanDone {
                    status,
                    count: r.u32()?,
                }
            }
            3 => {
                let reason = r.u32()?;
                check(reason <= 5)?;
                Self::JoinFailed(reason)
            }
            4 => {
                let up = r.u32()?;
                let reason = r.u32()?;
                if up == 0 {
                    check(reason <= 2)?;
                    r.zero(84)?;
                    Self::LinkDown(reason)
                } else {
                    check(up == 1 && reason == 0)?;
                    Self::LinkUp(Network::get(&mut r, 20)?, Quality::get(&mut r)?)
                }
            }
            5 => Self::Quality(Quality::get(&mut r)?),
            6 => Self::Ready,
            _ => return Err(invalid()),
        };
        r.end()?;
        Ok((id, event))
    }
}
