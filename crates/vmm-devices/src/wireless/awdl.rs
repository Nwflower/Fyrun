//! AWDL v1 requests and events, including the four-byte clock tail padding.
use super::{
    Result,
    wire::{Reader, Writer, check, invalid},
};

/// IEEE 802.11ax-2021 §9.4.2.248, excluding Element ID, Length and Extension ID.
/// Borrow the backend's bytes without altering the RWLN v1 guest ABI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeCapabilities<'a>(&'a [u8]);

impl<'a> HeCapabilities<'a> {
    /// Check the variable field lengths implied by the HE PHY capabilities.
    pub fn from_body(body: &'a [u8]) -> Result<Self> {
        let mut r = Reader(body);
        r.take(6)?; // HE MAC
        let phy = r.bytes::<11>()?;
        // One pair of Rx/Tx MCS maps through 80 MHz, plus 160 and/or 80+80.
        let extra = (phy[0] & 0x18).count_ones() as usize;
        r.take(4 * (1 + extra))?;
        if phy[6] & 0x80 != 0 {
            let header = *r.0.first().ok_or_else(invalid)?;
            let streams = usize::from(header & 7) + 1;
            let units = ((header >> 3) & 15).count_ones() as usize;
            // Seven header bits and two three-bit thresholds per NSS/RU pair.
            r.take((7 + 6 * streams * units).div_ceil(8))?;
        }
        r.end()?;
        Ok(Self(body))
    }
    pub fn body(self) -> &'a [u8] {
        self.0
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Channel {
    pub channel: u8,
    pub band: u8,
    pub width: u16,
}
impl Channel {
    fn put(self, w: &mut Writer) {
        w.put([self.channel, self.band]);
        w.u16(self.width)
    }
    fn get(r: &mut Reader<'_>) -> Result<Self> {
        Ok(Self {
            channel: r.byte()?,
            band: r.byte()?,
            width: r.u16()?,
        })
    }
    fn windows(r: &mut Reader<'_>) -> Result<[Self; 16]> {
        let mut a = [Self::default(); 16];
        for c in &mut a {
            *c = Self::get(r)?
        }
        Ok(a)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Request<'a> {
    Power {
        on: bool,
        address: [u8; 6],
    },
    Template {
        period: u32,
        records: &'a [u8],
    },
    Repeat {
        offset: u32,
        windows: u32,
        records: &'a [u8],
    },
    Send {
        to: [u8; 6],
        subtype: u8,
        when: u8,
        window: u32,
        offset: u32,
        within: u32,
        records: &'a [u8],
    },
    Role {
        role: u32,
        master: [u8; 6],
        top: [u8; 6],
        top_metric: u32,
        metric: u32,
        election: u16,
        depth: u8,
        flags: u8,
    },
    Sequence {
        master: Channel,
        windows: [Channel; 16],
    },
}
fn tail<'a>(r: &mut Reader<'a>, max: usize) -> Result<&'a [u8]> {
    check(r.0.len() <= max)?;
    r.take(r.0.len())
}
impl<'a> Request<'a> {
    pub fn decode(bytes: &'a [u8]) -> Result<(u32, Self)> {
        let (kind, id, mut r) = Reader::header(bytes, 1848)?;
        let request = match kind {
            1 => {
                let on = r.u32()?;
                check(on <= 1)?;
                let address = r.bytes()?;
                r.zero(2)?;
                Self::Power {
                    on: on != 0,
                    address,
                }
            }
            2 => Self::Template {
                period: r.u32()?,
                records: tail(&mut r, 1828)?,
            },
            3 => Self::Repeat {
                offset: r.u32()?,
                windows: r.u32()?,
                records: tail(&mut r, 1200)?,
            },
            4 => {
                let to = r.bytes()?;
                let subtype = r.byte()?;
                let when = r.byte()?;
                check(when <= 2)?;
                Self::Send {
                    to,
                    subtype,
                    when,
                    window: r.u32()?,
                    offset: r.u32()?,
                    within: r.u32()?,
                    records: tail(&mut r, 1200)?,
                }
            }
            5 => {
                let role = r.u32()?;
                check(matches!(role, 1 | 2))?;
                Self::Role {
                    role,
                    master: r.bytes()?,
                    top: r.bytes()?,
                    top_metric: r.u32()?,
                    metric: r.u32()?,
                    election: r.u16()?,
                    depth: r.byte()?,
                    flags: r.byte()?,
                }
            }
            6 => Self::Sequence {
                master: Channel::get(&mut r)?,
                windows: Channel::windows(&mut r)?,
            },
            _ => return Err(invalid()),
        };
        r.end()?;
        Ok((id, request))
    }
    pub fn encode(&self, id: u32) -> Result<Vec<u8>> {
        let mut w = Writer::default();
        let kind = match self {
            Self::Power { on, address } => {
                w.u32(*on as u32);
                w.put(address);
                w.u16(0);
                1
            }
            Self::Template { period, records } => {
                check(records.len() <= 1828)?;
                w.u32(*period);
                w.put(records);
                2
            }
            Self::Repeat {
                offset,
                windows,
                records,
            } => {
                check(records.len() <= 1200)?;
                w.u32(*offset);
                w.u32(*windows);
                w.put(records);
                3
            }
            Self::Send {
                to,
                subtype,
                when,
                window,
                offset,
                within,
                records,
            } => {
                check(records.len() <= 1200 && *when <= 2)?;
                w.put(to);
                w.put([*subtype, *when]);
                w.u32(*window);
                w.u32(*offset);
                w.u32(*within);
                w.put(records);
                4
            }
            Self::Role {
                role,
                master,
                top,
                top_metric,
                metric,
                election,
                depth,
                flags,
            } => {
                check(matches!(role, 1 | 2))?;
                w.u32(*role);
                w.put(master);
                w.put(top);
                w.u32(*top_metric);
                w.u32(*metric);
                w.u16(*election);
                w.put([*depth, *flags]);
                5
            }
            Self::Sequence { master, windows } => {
                master.put(&mut w);
                for c in windows {
                    c.put(&mut w)
                }
                6
            }
        };
        Ok(w.record(kind, id))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    State {
        state: u32,
        address: [u8; 6],
    },
    Frame {
        time: u64,
        channel: Channel,
        signal: i16,
        from: [u8; 6],
        flags: u32,
        body: Vec<u8>,
    },
    Clock {
        now: u64,
        start: u64,
        window: u32,
        master: [u8; 6],
        windows: [Channel; 16],
    },
    Sent(u32),
}
impl Event {
    pub fn encode(&self, id: u32) -> Result<Vec<u8>> {
        let mut w = Writer::default();
        let kind = match self {
            Self::State { state, address } => {
                check(*state <= 3)?;
                w.u32(*state);
                w.put(address);
                w.u16(0);
                1
            }
            Self::Frame {
                time,
                channel,
                signal,
                from,
                flags,
                body,
            } => {
                check(body.len() <= 2304)?;
                w.u64(*time);
                channel.put(&mut w);
                w.u16(*signal as u16);
                w.put(from);
                w.u32(*flags);
                w.put(body);
                2
            }
            Self::Clock {
                now,
                start,
                window,
                master,
                windows,
            } => {
                w.u64(*now);
                w.u64(*start);
                w.u32(*window);
                w.put(master);
                w.u16(0);
                for c in windows {
                    c.put(&mut w)
                }
                w.u32(0);
                3
            }
            Self::Sent(result) => {
                check(*result <= 3)?;
                w.u32(*result);
                4
            }
        };
        Ok(w.record(kind, id))
    }
    pub fn decode(bytes: &[u8]) -> Result<(u32, Self)> {
        let (kind, id, mut r) = Reader::header(bytes, 2344)?;
        let event = match kind {
            1 => {
                let state = r.u32()?;
                check(state <= 3)?;
                let address = r.bytes()?;
                r.zero(2)?;
                Self::State { state, address }
            }
            2 => Self::Frame {
                time: r.u64()?,
                channel: Channel::get(&mut r)?,
                signal: r.u16()? as i16,
                from: r.bytes()?,
                flags: r.u32()?,
                body: tail(&mut r, 2304)?.to_vec(),
            },
            3 => {
                let now = r.u64()?;
                let start = r.u64()?;
                let window = r.u32()?;
                let master = r.bytes()?;
                r.zero(2)?;
                let windows = Channel::windows(&mut r)?;
                r.zero(4)?;
                Self::Clock {
                    now,
                    start,
                    window,
                    master,
                    windows,
                }
            }
            4 => {
                let result = r.u32()?;
                check(result <= 3)?;
                Self::Sent(result)
            }
            _ => return Err(invalid()),
        };
        r.end()?;
        Ok((id, event))
    }
}
