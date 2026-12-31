use super::{
    Address, Advertising, Announcement, CAPACITY, Reception, Transmission, protocol::Reply,
};
use std::{
    collections::{BTreeMap, VecDeque},
    time::{Duration, Instant},
};

#[derive(Default)]
struct Radio {
    inbox: VecDeque<Reception>,
    dropped: u64,
    scan: bool,
    filter: bool,
    advertising: Option<(Advertising, Instant)>,
    subscribed: bool,
    announcement: Option<Announcement>,
    links: BTreeMap<u16, Address>,
}
impl Radio {
    fn enqueue(&mut self, packet: Reception) {
        if self.inbox.len() < CAPACITY {
            self.inbox.push_back(packet);
        } else {
            self.dropped = self.dropped.saturating_add(1);
        }
    }
    fn remove(&mut self, handle: u16, reason: u8) {
        self.links.remove(&handle);
        let [lo, hi] = handle.to_le_bytes();
        self.enqueue(Reception::H4(vec![4, 5, 4, 0, lo, hi, reason]));
    }
    fn address(&self, id: Address) -> (Address, bool) {
        self.advertising
            .as_ref()
            .map_or((id, false), |(a, _)| (a.address, a.random))
    }
}
#[derive(Default)]
pub(super) struct Switch {
    radios: BTreeMap<Address, Radio>,
}

fn connection(status: u8, handle: u16, role: u8, (addr, random): (Address, bool)) -> Reception {
    let [lo, hi] = handle.to_le_bytes();
    let mut event = vec![4, 0x3e, 19, 1, status, lo, hi, role, random as u8];
    event.extend(addr);
    event.extend([24, 0, 0, 0, 200, 0, 0]);
    Reception::H4(event)
}

impl Switch {
    pub fn register(&mut self, id: Address) -> bool {
        if self.radios.contains_key(&id) {
            return false;
        }
        self.radios.insert(id, Radio::default());
        true
    }
    pub fn unregister(&mut self, id: Address) {
        if let Some(radio) = self.radios.remove(&id) {
            for (handle, remote) in radio.links {
                if let Some(r) = self.radios.get_mut(&remote) {
                    r.remove(handle, 8);
                }
            }
        }
    }
    fn connect(&mut self, src: Address, address: Address) {
        let target = self.radios.iter().find_map(|(&id, r)| {
            (id != src && r.address(id).0 == address && r.inbox.len() < CAPACITY).then_some(id)
        });
        let Some(dst) = target else {
            if let Some(r) = self.radios.get_mut(&src) {
                r.enqueue(connection(0x3e, 0, 0, (address, false)));
            }
            return;
        };
        let a = &self.radios[&src];
        let b = &self.radios[&dst];
        let Some(handle) =
            (1..=0xeff).find(|h| !a.links.contains_key(h) && !b.links.contains_key(h))
        else {
            if let Some(r) = self.radios.get_mut(&src) {
                r.enqueue(connection(9, 0, 0, (address, false)));
            }
            return;
        };
        let (local, remote) = (a.address(src), b.address(dst));
        if let Some(a) = self.radios.get_mut(&src) {
            a.links.insert(handle, dst);
            a.enqueue(connection(0, handle, 0, remote));
        }
        if let Some(b) = self.radios.get_mut(&dst) {
            b.links.insert(handle, src);
            b.enqueue(connection(0, handle, 1, local));
        }
    }
    fn advertise(&mut self, src: Address, ad: Advertising, repeat: bool) {
        let next = Instant::now() + Duration::from_micros(u64::from(ad.interval) * 625);
        for (&id, r) in &mut self.radios {
            if src == id {
                r.advertising = Some((ad.clone(), next));
            } else if r.scan && !(repeat && r.filter) {
                r.enqueue(report(&ad));
            }
        }
    }
    fn route(&mut self, src: Address, tx: Transmission) {
        use Transmission::*;
        let Some(radio) = self.radios.get_mut(&src) else {
            return;
        };
        match tx {
            Scan {
                enabled,
                filter_duplicates,
            } => {
                radio.scan = enabled;
                radio.filter = filter_duplicates;
                if enabled {
                    let reports = self
                        .radios
                        .iter()
                        .filter(|(id, _)| **id != src)
                        .filter_map(|(_, r)| r.advertising.as_ref().map(|(a, _)| report(a)))
                        .collect::<Vec<_>>();
                    if let Some(r) = self.radios.get_mut(&src) {
                        for p in reports {
                            r.enqueue(p);
                        }
                    }
                }
            }
            Advertise(Some(ad)) => self.advertise(src, ad, false),
            Advertise(None) => radio.advertising = None,
            Reset => {
                radio.scan = false;
                radio.advertising = None;
                radio.inbox.retain(|p| !matches!(p, Reception::H4(_)));
                for (h, dst) in std::mem::take(&mut radio.links) {
                    if let Some(r) = self.radios.get_mut(&dst) {
                        r.remove(h, 0x13);
                    }
                }
            }
            Connect(dst) => self.connect(src, dst),
            Disconnect(h) => {
                if let Some(&dst) = radio.links.get(&h) {
                    radio.remove(h, 0x16);
                    if let Some(r) = self.radios.get_mut(&dst) {
                        r.remove(h, 0x13);
                    }
                } else {
                    let [lo, hi] = h.to_le_bytes();
                    radio.enqueue(Reception::H4(vec![4, 5, 4, 2, lo, hi, 0]));
                }
            }
            Acl(bytes) => {
                let handle = u16::from_le_bytes([bytes[1], bytes[2]]) & 0xfff;
                let [lo, hi] = handle.to_le_bytes();
                if let Some(&dst) = radio.links.get(&handle) {
                    radio.enqueue(Reception::H4(vec![4, 0x13, 5, 1, lo, hi, 1, 0]));
                    if let Some(r) = self.radios.get_mut(&dst) {
                        r.enqueue(Reception::H4(bytes));
                    }
                } else {
                    radio.dropped = radio.dropped.saturating_add(1);
                }
            }
            Subscribe(enabled) => {
                radio.subscribed = enabled;
                if !enabled {
                    radio.announcement = None;
                    radio.inbox.retain(|p| matches!(p, Reception::H4(_)));
                    return;
                }
                let peers = self
                    .radios
                    .iter()
                    .filter(|(id, _)| **id != src)
                    .filter_map(|(_, r)| r.announcement.clone())
                    .collect::<Vec<_>>();
                if let Some(r) = self.radios.get_mut(&src) {
                    for peer in peers {
                        r.enqueue(Reception::Peer(peer));
                    }
                }
            }
            Announce(a) => {
                radio.announcement = Some(a.clone());
                for (&id, r) in &mut self.radios {
                    if src != id && r.subscribed {
                        r.enqueue(Reception::Peer(a.clone()));
                    }
                }
            }
            Data(bytes) => {
                for (&id, r) in &mut self.radios {
                    if src != id && r.subscribed {
                        r.enqueue(Reception::Data(bytes.clone()));
                    }
                }
            }
            Action { to, body } => {
                let from = radio.announcement.as_ref().map_or(src, |a| a.mac);
                for (&id, r) in &mut self.radios {
                    if src != id
                        && r.subscribed
                        && (to[0] & 1 != 0 || r.announcement.as_ref().map_or(id, |a| a.mac) == to)
                    {
                        r.enqueue(Reception::Action {
                            from,
                            body: body.clone(),
                        });
                    }
                }
            }
        }
    }
    pub fn poll(&mut self, id: Address, tx: Option<Transmission>) -> Reply {
        // Only the session that successfully registered this address calls poll.
        let packet = self.radios.get_mut(&id).and_then(|r| r.inbox.pop_front());
        if let Some(t) = tx {
            self.route(id, t);
        }
        if let Some((ad, deadline)) = &self.radios[&id].advertising
            && Instant::now() >= *deadline
        {
            self.advertise(id, ad.clone(), true);
        }
        let r = &self.radios[&id];
        Reply {
            packet,
            dropped: r.dropped,
            connected: !r.links.is_empty(),
        }
    }
}

fn report(ad: &Advertising) -> Reception {
    let n = ad.data.len() as u8;
    let mut bytes = vec![
        4,
        0x3e,
        12 + n,
        2,
        1,
        if ad.kind == 4 { 1 } else { ad.kind },
        ad.random as u8,
    ];
    bytes.extend(ad.address);
    bytes.push(n);
    bytes.extend(&ad.data);
    bytes.push(super::RSSI as u8);
    Reception::H4(bytes)
}
