//! RWLN station and AWDL adapters. No guest keys or borrowed DMA spans are retained.
use super::{
    Result,
    adapter::{Adapter, Image, Reader, device, ensure, queue},
};
use crate::{
    virtio::{
        NetBackend,
        SendOutcome::{self, Sent, WouldBlock},
    },
    wireless::{
        AwdlCapabilities, Side, WlanBackend,
        awdl::{self, Channel, Event as A, Request as AR},
        station::{self, Event as S, Request as SR},
    },
};
use fyrun_types::wireless::{
    Address, Announcement, Queue, RSSI, RadioPeer, Reception, StationNetwork, Transmission as Tx,
};
use std::{collections::VecDeque, sync::Arc};

pub type HostWlanAdapter<P> = Adapter<Wlan, P>;
const LIMIT: usize = 64;
const SSID: &[u8] = b"Reims";
const HE: [u8; 21] = [0; 21];
const BSSID: Address = [2, 0, 0, 0, 0, 1];

pub struct Wlan {
    mac: Address,
    driver: u32,
    link: bool,
    running: [bool; 2],
    power: bool,
    ad: Announcement,
    events: VecDeque<(u32, S)>,
    management: VecDeque<(u32, A)>,
    wifi: VecDeque<Vec<u8>>,
    awdl: VecDeque<Vec<u8>>,
}
fn channel([channel, band, a, b]: [u8; 4]) -> Channel {
    Channel {
        channel,
        band,
        width: u16::from_le_bytes([a, b]),
    }
}
fn l2(bytes: &[u8]) -> Result<Vec<u8>> {
    ensure((14..=1518).contains(&bytes.len()))?;
    Ok(bytes.to_vec())
}
fn unicast(mac: Address) -> bool {
    mac != [0; 6] && mac[0] & 1 == 0
}
impl Wlan {
    fn new(mac: Address) -> Self {
        Self {
            mac,
            driver: 0,
            link: false,
            running: [false; 2],
            power: false,
            ad: Announcement {
                mac,
                sequence: [[6, 1, 20, 0]; 16],
                he: Some(HE.to_vec()),
                metric: 0,
            },
            events: VecDeque::new(),
            management: VecDeque::new(),
            wifi: VecDeque::new(),
            awdl: VecDeque::new(),
        }
    }
    fn subscription(&self) -> Vec<Tx> {
        if self.running[1] && self.power {
            vec![Tx::Subscribe(true), Tx::Announce(self.ad.clone())]
        } else {
            vec![Tx::Subscribe(false)]
        }
    }
    fn management(&self, p: &impl RadioPeer) -> Result<Option<(u32, A)>> {
        let event = match p.try_recv(Queue::Management)? {
            None => return Ok(None),
            Some(Reception::Peer(peer)) => A::Clock {
                now: 0,
                start: 0,
                window: 0,
                master: if (peer.metric, peer.mac) > (self.ad.metric, self.ad.mac) {
                    peer.mac
                } else {
                    self.ad.mac
                },
                windows: peer.sequence.map(channel),
            },
            Some(Reception::Action { from, body }) => A::Frame {
                time: 0,
                channel: channel(self.ad.sequence[0]),
                signal: RSSI.into(),
                from,
                flags: 0,
                body,
            },
            _ => return Err(device("unexpected AWDL management packet")),
        };
        Ok(Some((0, event)))
    }
    fn frame(p: &impl RadioPeer) -> Result<Option<Vec<u8>>> {
        match p.try_recv(Queue::Data)? {
            Some(Reception::Data(frame)) => Ok(Some(frame)),
            None => Ok(None),
            _ => Err(device("unexpected AWDL data packet")),
        }
    }
}
impl Image for Wlan {
    const MAGIC: [u8; 4] = *b"HWL1";
    fn ready(&self, p: &impl RadioPeer) -> Result<()> {
        p.connected_acl().map(drop)
    }
    fn capture(&mut self, p: &impl RadioPeer) -> Result<()> {
        while self.awdl.len() < LIMIT
            && let Some(frame) = Self::frame(p)?
        {
            self.awdl.push_back(frame);
        }
        while self.management.len() < LIMIT
            && let Some(event) = self.management(p)?
        {
            self.management.push_back(event);
        }
        ensure(self.awdl.len() < LIMIT && self.management.len() < LIMIT)
    }
    fn encode(&self, out: &mut Vec<u8>) -> Result<()> {
        out.extend(self.mac);
        out.extend(self.driver.to_le_bytes());
        out.extend([
            self.link as u8,
            self.running[0] as u8,
            self.running[1] as u8,
            self.power as u8,
        ]);
        out.extend(self.ad.mac);
        out.extend(self.ad.sequence.as_flattened());
        out.extend(self.ad.metric.to_le_bytes());
        queue(out, &self.events, |(id, e)| e.encode(*id))?;
        queue(out, &self.management, |(id, e)| e.encode(*id))?;
        queue(out, &self.wifi, |b| l2(b))?;
        queue(out, &self.awdl, |b| l2(b))
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let mut s = Self::new(r.bytes()?);
        s.driver = r.word()?;
        s.link = r.flag()?;
        s.running = [r.flag()?, r.flag()?];
        s.power = r.flag()?;
        s.ad.mac = r.bytes()?;
        ensure(
            unicast(s.mac)
                && unicast(s.ad.mac)
                && (!s.link || s.running[0])
                && (!s.power || s.running[1]),
        )?;
        for window in &mut s.ad.sequence {
            *window = r.bytes()?;
        }
        s.ad.metric = r.word()?;
        s.events = r.queue(LIMIT, S::decode)?;
        s.management = r.queue(LIMIT, A::decode)?;
        s.wifi = r.queue(LIMIT, l2)?;
        s.awdl = r.queue(LIMIT, l2)?;
        Ok(s)
    }
    fn publish(&self, net: Option<&dyn StationNetwork>) -> Result<Vec<Tx>> {
        if let Some(net) = net {
            net.set_mac(self.mac)?;
        }
        Ok(self.subscription())
    }
}
impl<P: RadioPeer> HostWlanAdapter<P> {
    pub fn new(peer: Arc<P>, net: Option<P::Station>) -> Result<Self> {
        let id = peer.address();
        ensure(unicast(id))?;
        if let Some(net) = &net {
            net.set_mac(id)?;
        }
        let host = net.is_some();
        Ok(Self::create(id, Some(peer), net, host, Wlan::new(id)))
    }
    /// Detached validation only. Never performs live radio I/O.
    pub fn detached(id: Address, host: bool) -> Self {
        Self::create(id, None, None, host, Wlan::new(id))
    }
    fn address(&self, s: &mut Wlan, mac: Address) -> Result<()> {
        ensure(unicast(mac))?;
        if let Some(net) = &self.net {
            net.set_mac(mac)?;
        }
        s.mac = mac;
        Ok(())
    }
}
impl<P: RadioPeer> NetBackend for HostWlanAdapter<P> {
    fn link_up(&self) -> Result<bool> {
        self.with(|s| Ok(s.link && self.net.as_ref().is_none_or(StationNetwork::link_up)))
    }
    fn set_mac(&self, mac: Address) -> Result<()> {
        self.with(|s| self.address(s, mac))
    }
    fn send(&self, frame: &[u8]) -> Result<SendOutcome> {
        self.with(|s| {
            if let Some(net) = &self.net {
                return Ok(if net.try_send_frame(frame)? {
                    Sent
                } else {
                    WouldBlock
                });
            }
            if s.wifi.len() >= LIMIT {
                return Ok(WouldBlock);
            }
            s.wifi.push_back(l2(frame)?);
            Ok(Sent)
        })
    }
    fn receive(&self) -> Result<Option<Vec<u8>>> {
        self.with(|s| {
            if let Some(net) = &self.net {
                net.receive_frame()
            } else {
                Ok(s.wifi.pop_front())
            }
        })
    }
}
impl<P: RadioPeer> WlanBackend for HostWlanAdapter<P> {
    fn awdl_capabilities(&self) -> Option<AwdlCapabilities> {
        Some(AwdlCapabilities {
            channels: 7,
            ..Default::default()
        })
    }
    fn awdl_he_capabilities(&self) -> Option<awdl::HeCapabilities<'_>> {
        match awdl::HeCapabilities::from_body(&HE) {
            Ok(caps) => Some(caps),
            Err(e) => {
                eprintln!("invalid AWDL HE capabilities: {e}");
                None
            }
        }
    }
    fn start(&self, side: Side) -> Result<()> {
        self.with(|s| {
            if side == Side::Awdl {
                ensure(
                    self.bus()?
                        .try_batch(vec![Tx::Subscribe(true), Tx::Announce(s.ad.clone())])?,
                )?;
                s.power = true;
            }
            s.running[side as usize] = true;
            Ok(())
        })
    }
    fn stop(&self, side: Side) -> Result<()> {
        // A frozen preflight controller drops its private pins without live I/O.
        if self.peer.is_none() {
            return Ok(());
        }
        self.with(|s| {
            if side == Side::Awdl {
                ensure(self.bus()?.try_send(Tx::Subscribe(false))?)?;
                s.power = false;
                s.awdl.clear();
                s.management.clear();
            } else {
                s.link = false;
                s.events.clear();
                s.wifi.clear();
            }
            s.running[side as usize] = false;
            Ok(())
        })
    }
    fn reset(&self) -> Result<()> {
        self.with(|s| {
            ensure(self.bus()?.try_send(Tx::Subscribe(false))?)?;
            self.address(s, self.id)?;
            *s = Wlan::new(self.id);
            Ok(())
        })
    }
    fn link(&self, up: bool) -> Result<()> {
        if self.peer.is_none() && !up {
            return Ok(());
        }
        self.with(|s| {
            s.link = up;
            Ok(())
        })
    }
    fn driver(&self, word: u32) -> Result<()> {
        self.with(|s| {
            s.driver = word;
            Ok(())
        })
    }
    fn request(&self, id: u32, req: SR<'_>) -> Result<SendOutcome> {
        let network = || station::Network {
            ssid: SSID.to_vec(),
            bssid: BSSID,
            channel: 6,
            center: 6,
            band: 1,
            width: 20,
            signal: RSSI.into(),
            noise: -90,
            beacon_interval: 100,
            capability: 1,
            ..Default::default()
        };
        self.with(|s| {
            if s.events.len() + 2 > LIMIT {
                return Ok(WouldBlock);
            }
            let event = match req {
                SR::Scan(name) => {
                    let found = name.is_empty() || name == SSID;
                    if found {
                        s.events.push_back((id, S::Network(network())));
                    }
                    S::ScanDone {
                        status: 0,
                        count: found as u32,
                    }
                }
                SR::ScanStop => S::ScanDone {
                    status: 1,
                    count: 0,
                },
                SR::Join {
                    ssid,
                    bssid,
                    security,
                    ..
                } if ssid == SSID && security == 0 && (bssid == BSSID || bssid == [0; 6]) => {
                    S::LinkUp(
                        network(),
                        station::Quality {
                            signal: RSSI.into(),
                            noise: -90,
                            width: 20,
                            streams: 1,
                            ..Default::default()
                        },
                    )
                }
                SR::Join { .. } => S::JoinFailed(1),
                SR::Leave | SR::Power(0) => S::LinkDown(0),
                SR::Power(_) => S::Ready,
                SR::Address(mac) => {
                    self.address(s, mac)?;
                    S::Ready
                }
            };
            s.events.push_back((id, event));
            Ok(Sent)
        })
    }
    fn event(&self) -> Result<Option<(u32, S)>> {
        self.with(|s| Ok(s.events.pop_front()))
    }
    fn awdl_request(&self, id: u32, req: AR<'_>) -> Result<SendOutcome> {
        self.with(|s| {
            if s.management.len() >= LIMIT {
                return Ok(WouldBlock);
            }
            let mut ad = s.ad.clone();
            let mut power = s.power;
            let mut tx = vec![];
            let event = match req {
                AR::Power { on, address } => {
                    power = on;
                    if unicast(address) {
                        ad.mac = address;
                    }
                    tx.push(Tx::Subscribe(on));
                    if on {
                        tx.push(Tx::Announce(ad.clone()));
                    }
                    A::State {
                        state: on as u32,
                        address: ad.mac,
                    }
                }
                AR::Sequence { windows, .. } => {
                    ad.sequence = windows.map(|c| {
                        let [a, b] = c.width.to_le_bytes();
                        [c.channel, c.band, a, b]
                    });
                    if power {
                        tx.push(Tx::Announce(ad.clone()));
                    }
                    A::Sent(0)
                }
                AR::Role { metric, .. } => {
                    ad.metric = metric;
                    if power {
                        tx.push(Tx::Announce(ad.clone()));
                    }
                    A::Sent(0)
                }
                AR::Send { to, records, .. } if power => {
                    tx.push(Tx::Action {
                        to,
                        body: records.to_vec(),
                    });
                    A::Sent(0)
                }
                AR::Template { records, .. } | AR::Repeat { records, .. } if power => {
                    tx.push(Tx::Action {
                        to: [255; 6],
                        body: records.to_vec(),
                    });
                    A::Sent(0)
                }
                _ => A::Sent(1),
            };
            if !tx.is_empty() && !self.bus()?.try_batch(tx)? {
                return Ok(WouldBlock);
            }
            s.ad = ad;
            s.power = power;
            s.management.push_back((id, event));
            Ok(Sent)
        })
    }
    fn awdl_event(&self) -> Result<Option<(u32, A)>> {
        self.with(|s| {
            if let Some(event) = s.management.pop_front() {
                Ok(Some(event))
            } else if s.power {
                s.management(self.bus()?)
            } else {
                Ok(None)
            }
        })
    }
    fn awdl_send(&self, frame: &[u8]) -> Result<SendOutcome> {
        self.with(|s| {
            Ok(if s.power && self.bus()?.try_send(Tx::Data(l2(frame)?))? {
                Sent
            } else {
                WouldBlock
            })
        })
    }
    fn awdl_receive(&self) -> Result<Option<Vec<u8>>> {
        self.with(|s| {
            if !s.power {
                Ok(None)
            } else if let Some(frame) = s.awdl.pop_front() {
                Ok(Some(frame))
            } else {
                Wlan::frame(self.bus()?)
            }
        })
    }
}
