//! Legacy LE controller commands and complete H4 packets behind the USB transport.
use super::{
    Result,
    adapter::{Adapter, Image, Reader, blob, device, ensure, queue},
};
use crate::wireless::BtBackend;
use fyrun_types::wireless::{
    Address, Advertising, MAX_ACL, Queue, RadioPeer, Reception, StationNetwork, Transmission as Tx,
};
use std::{collections::VecDeque, sync::Arc};

pub type HostBtAdapter<P> = Adapter<Bluetooth, P>;
const LIMIT: usize = 128;

pub struct Bluetooth {
    ad: Advertising,
    enabled: bool,
    scan: bool,
    filter: bool,
    random: Address,
    input: VecDeque<Vec<u8>>,
    offset: usize,
}
impl Bluetooth {
    fn new(id: Address) -> Self {
        Self {
            ad: Advertising {
                kind: 0,
                random: false,
                address: id,
                channels: 7,
                interval: 160,
                data: vec![],
            },
            enabled: false,
            scan: false,
            filter: false,
            random: id,
            input: VecDeque::new(),
            offset: 0,
        }
    }
    fn advertisement(&self) -> Tx {
        Tx::Advertise(self.enabled.then(|| self.ad.clone()))
    }
    fn scanning(&self) -> Tx {
        Tx::Scan {
            enabled: self.scan,
            filter_duplicates: self.filter,
        }
    }
    fn pull(&mut self, peer: &impl RadioPeer) -> Result<bool> {
        match peer.try_recv(Queue::Bluetooth)? {
            Some(Reception::H4(b)) => {
                self.input.push_back(b);
                Ok(true)
            }
            None => Ok(false),
            _ => Err(device("non-H4 Bluetooth data")),
        }
    }
}
fn validate_h4(b: &[u8]) -> Result<Vec<u8>> {
    ensure(match b {
        [4, _, n, rest @ ..] => rest.len() == *n as usize,
        [2, _, _, lo, hi, rest @ ..] => {
            rest.len() <= MAX_ACL && rest.len() == u16::from_le_bytes([*lo, *hi]) as usize
        }
        _ => false,
    })?;
    Ok(b.to_vec())
}
impl Image for Bluetooth {
    const MAGIC: [u8; 4] = *b"HBT1";
    fn ready(&self, p: &impl RadioPeer) -> Result<()> {
        // A live link belongs to two independent guests. Never rewind one end.
        ensure(!p.connected_acl()?)
    }
    fn capture(&mut self, p: &impl RadioPeer) -> Result<()> {
        while self.input.len() < LIMIT && self.pull(p)? {}
        ensure(self.input.len() < LIMIT)
    }
    fn encode(&self, out: &mut Vec<u8>) -> Result<()> {
        out.extend([
            self.enabled as u8,
            self.scan as u8,
            self.filter as u8,
            self.ad.random as u8,
            self.ad.kind,
            self.ad.channels,
        ]);
        out.extend(self.ad.address);
        out.extend(self.random);
        out.extend(self.ad.interval.to_le_bytes());
        blob(out, &self.ad.data);
        out.extend((self.offset as u32).to_le_bytes());
        queue(out, &self.input, |b| validate_h4(b))
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let (enabled, scan, filter, is_random) = (r.flag()?, r.flag()?, r.flag()?, r.flag()?);
        let [kind, channels] = r.bytes()?;
        let address = r.bytes()?;
        let random = r.bytes()?;
        let ad = Advertising {
            kind,
            random: is_random,
            address,
            channels,
            interval: u16::from_le_bytes(r.bytes()?),
            data: r.blob()?,
        };
        ensure(ad.valid() && (!is_random || random == address))?;
        let offset = r.word()? as usize;
        let input = r.queue(LIMIT, validate_h4)?;
        ensure(offset == 0 || input.front().is_some_and(|p| offset < p.len()))?;
        Ok(Self {
            ad,
            enabled,
            scan,
            filter,
            random,
            input,
            offset,
        })
    }
    fn publish(&self, _: Option<&dyn StationNetwork>) -> Result<Vec<Tx>> {
        Ok(vec![self.advertisement(), self.scanning()])
    }
}
impl<P: RadioPeer> HostBtAdapter<P> {
    pub fn new(peer: Arc<P>) -> Self {
        let id = peer.address();
        Self::create(id, Some(peer), None, false, Bluetooth::new(id))
    }
    /// Detached validation only. Never performs live radio I/O.
    pub fn detached(id: Address) -> Self {
        Self::create(id, None, None, false, Bluetooth::new(id))
    }
    fn submit(&self, tx: Tx) -> Result<()> {
        ensure(self.bus()?.try_send(tx)?)
    }
    fn command(&self, b: &mut Bluetooth, op: u16, p: &[u8]) -> Result<()> {
        let [lo, hi] = op.to_le_bytes();
        let mut status = 0;
        let mut result = vec![];
        let mut asynchronous = false;
        match (op, p) {
            (0x0c03, []) => {
                self.submit(Tx::Reset)?;
                *b = Bluetooth::new(self.id);
            }
            (0x1009, []) => result.extend(self.id),
            (0x1001, []) => result.extend([8, 1, 0, 8, 0xff, 0xff, 1, 0]),
            (0x1002, []) => {
                result.resize(64, 0);
                result[5] = 0xc0;
                result[14] = 0xb8;
                result[25] = 0xf7;
                result[26] = 0x1e;
            }
            (0x1003, []) => result.extend([0, 0, 0, 0, 0x60, 0, 0, 0]),
            (0x1005, []) => result.extend([0, 16, 0, 16, 0, 0, 0]),
            (0x2002, []) => result.extend([0, 16, 16]),
            (0x2003, []) => result.extend([0; 8]),
            (0x2007, []) => result.push(0),
            (0x201c, []) => result.extend([7, 0, 0, 0, 0, 0, 0, 0]),
            (0x2001 | 0x0c01, [..]) if p.len() == 8 => {}
            (0x200b, [kind, _, _, _, _, own, policy])
                if *kind <= 1 && *own <= 3 && *policy <= 3 => {}
            (0x2005, addr) if addr.len() == 6 && !b.enabled => {
                b.random.copy_from_slice(addr);
                if b.ad.random {
                    b.ad.address = b.random;
                }
            }
            (0x2006, params) if params.len() == 15 && !b.enabled => {
                let mut ad = b.ad.clone();
                ad.interval = if params[4] == 1 {
                    32
                } else {
                    u16::from_le_bytes([params[0], params[1]])
                };
                ad.kind = params[4];
                ad.random = params[5] & 1 != 0;
                ad.address = if ad.random { b.random } else { self.id };
                ad.channels = params[13];
                if ad.valid() {
                    b.ad = ad;
                } else {
                    status = 0x12;
                }
            }
            (0x2008, [n, data @ ..])
                if *n <= 31 && (*n as usize <= data.len()) && data.len() <= 31 =>
            {
                let mut ad = b.ad.clone();
                ad.data = data[..*n as usize].to_vec();
                if b.enabled {
                    self.submit(Tx::Advertise(Some(ad.clone())))?;
                }
                b.ad = ad;
            }
            (0x200a, [enabled]) if *enabled <= 1 => {
                self.submit(Tx::Advertise((*enabled != 0).then(|| b.ad.clone())))?;
                b.enabled = *enabled != 0;
            }
            (0x200c, [enabled, filter]) if *enabled <= 1 && *filter <= 1 => {
                self.submit(Tx::Scan {
                    enabled: *enabled != 0,
                    filter_duplicates: *filter != 0,
                })?;
                b.scan = *enabled != 0;
                b.filter = *filter != 0;
            }
            (0x200d, params) if params.len() == 25 => {
                self.submit(Tx::Connect(params[6..12].try_into().map_err(device)?))?;
                asynchronous = true;
            }
            (0x0406, [a, c, _]) => {
                let handle = u16::from_le_bytes([*a, *c]);
                if (1..=0xeff).contains(&handle) {
                    self.submit(Tx::Disconnect(handle))?;
                } else {
                    status = 0x12;
                }
                asynchronous = true;
            }
            (0x2005 | 0x2006 | 0x2008 | 0x200a..=0x200d, _) => status = 0x12,
            _ => status = 1,
        }
        let mut event = if asynchronous {
            vec![4, 0x0f, 4, status, 1, lo, hi]
        } else {
            vec![4, 14, 4 + result.len() as u8, 1, lo, hi, status]
        };
        event.extend(result);
        b.input.push_back(event);
        Ok(())
    }
}
impl<P: RadioPeer> BtBackend for HostBtAdapter<P> {
    fn read(&self, dst: &mut [u8]) -> Result<usize> {
        self.with(|b| {
            if b.input.is_empty() && !b.pull(self.bus()?)? {
                return Ok(0);
            }
            let packet = b.input.front().ok_or_else(|| device("empty H4 queue"))?;
            let n = (packet.len() - b.offset).min(dst.len());
            dst[..n].copy_from_slice(&packet[b.offset..b.offset + n]);
            b.offset += n;
            if b.offset == packet.len() {
                b.offset = 0;
                b.input.pop_front();
            }
            Ok(n)
        })
    }
    fn write(&self, packet: &[u8]) -> Result<()> {
        self.with(|b| match packet {
            [1, lo, hi, n, p @ ..] if *n as usize == p.len() && b.input.len() < LIMIT => {
                self.command(b, u16::from_le_bytes([*lo, *hi]), p)
            }
            [2, ..] => self.submit(Tx::Acl(packet.to_vec())),
            _ => Err(device("invalid H4 packet or full controller queue")),
        })
    }
    fn reset(&self) -> Result<()> {
        self.with(|b| {
            self.submit(Tx::Reset)?;
            *b = Bluetooth::new(self.id);
            Ok(())
        })
    }
}
