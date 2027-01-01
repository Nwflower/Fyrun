use super::process::Flow;
use super::queue::MAX_FRAME;
use super::worker::Link;
use super::{DNS_IP, GATEWAY_MAC, build_udp_ipv4_frame};
use fyrun_types::VmmError;
use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::time::{Duration, Instant};

const MAX_FLOWS: usize = 64;
const IDLE: Duration = Duration::from_secs(60);
const DNS_IDLE: Duration = Duration::from_secs(10);

struct Mapping {
    socket: UdpSocket,
    last_active: Instant,
    pending_dns: usize,
}

pub(super) struct Udp {
    flows: HashMap<Flow, Mapping>,
    // DNS uses a fresh source port for most queries. Reserve a separate,
    // bounded pool so long-lived UDP traffic cannot starve the resolver.
    dns: HashMap<Flow, Mapping>,
    // Keep the entire datagram to detect oversize replies without truncating them.
    buf: Vec<u8>,
}

impl Udp {
    pub fn new() -> Self {
        Self {
            flows: HashMap::new(),
            dns: HashMap::new(),
            buf: vec![0; 65_535],
        }
    }

    pub fn active(&self) -> bool {
        !self.flows.is_empty() || !self.dns.is_empty()
    }

    pub fn send(
        &mut self,
        key: Flow,
        target: SocketAddrV4,
        data: &[u8],
        now: Instant,
    ) -> io::Result<()> {
        let dns = key.remote_ip == DNS_IP && key.remote_port == 53;
        let pool = if dns { &mut self.dns } else { &mut self.flows };
        let count = pool.len();
        let mapping = match pool.entry(key) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                if count >= MAX_FLOWS {
                    return Err(io::Error::other("UDP mapping limit reached"));
                }
                let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
                socket.set_nonblocking(true)?;
                socket.connect(target)?;
                entry.insert(Mapping {
                    socket,
                    last_active: now,
                    pending_dns: 0,
                })
            }
        };
        if mapping.socket.send(data)? != data.len() {
            return Err(io::Error::other("short UDP send"));
        }
        mapping.last_active = now;
        if dns {
            mapping.pending_dns = mapping.pending_dns.saturating_add(1);
        }
        Ok(())
    }

    pub fn poll(&mut self, now: Instant, mac: [u8; 6], link: &mut dyn Link) {
        let mut poll = |key: &Flow, flow: &mut Mapping| {
            // Bound work even if one peer is continuously sending datagrams.
            for _ in 0..16 {
                match flow.socket.recv(&mut self.buf) {
                    Ok(n) => {
                        flow.last_active = now;
                        flow.pending_dns = flow.pending_dns.saturating_sub(1);
                        if n + 42 > MAX_FRAME {
                            link.error(VmmError::Device(format!("oversize UDP reply ({n} bytes)")));
                            continue;
                        }
                        link.emit(build_udp_ipv4_frame(
                            GATEWAY_MAC,
                            mac,
                            key.remote_ip,
                            key.remote_port,
                            key.guest_ip,
                            key.guest_port,
                            &self.buf[..n],
                        ));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => {
                        link.error(VmmError::Device(format!("recv UDP {key:?}: {e}")));
                        return false;
                    }
                }
            }
            true
        };
        // Keep a shared source port until all outstanding queries have a
        // reply. Lost packets and retransmissions expire on the shorter timer.
        self.dns.retain(|key, flow| {
            poll(key, flow)
                && flow.pending_dns != 0
                && now.duration_since(flow.last_active) < DNS_IDLE
        });
        self.flows
            .retain(|key, flow| poll(key, flow) && now.duration_since(flow.last_active) < IDLE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::{GATEWAY_IP, GUEST_IP};

    #[derive(Default)]
    struct Replies(Vec<Vec<u8>>);
    impl Link for Replies {
        fn next(&mut self, _: Duration, _: &mut Vec<Vec<u8>>) -> Option<Option<[u8; 6]>> {
            None
        }
        fn emit(&mut self, frame: Vec<u8>) {
            self.0.push(frame);
        }
        fn error(&mut self, error: VmmError) {
            panic!("{error}");
        }
    }

    #[test]
    fn full_udp_table_does_not_block_dns_or_drop_a_second_reply_on_the_same_port() {
        let mut udp = Udp::new();
        let mut replies = Replies::default();
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(4)))
            .unwrap();
        let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, socket.local_addr().unwrap().port());
        let now = Instant::now();
        let mut key = Flow {
            guest_ip: GUEST_IP,
            guest_port: 50000,
            remote_ip: GATEWAY_IP,
            remote_port: 123,
        };
        let mut buf = [0; 16];
        for _ in 0..MAX_FLOWS {
            udp.send(key, addr, b"normal", now).unwrap();
            socket.recv_from(&mut buf).unwrap();
            key.guest_port += 1;
        }
        assert!(udp.send(key, addr, b"full", now).is_err());
        key.remote_ip = DNS_IP;
        key.remote_port = 53;
        for _ in 0..2 {
            udp.send(key, addr, b"query", now).unwrap();
        }
        for i in 1..=2 {
            let (_, peer) = socket.recv_from(&mut buf).unwrap();
            socket.send_to(b"answer", peer).unwrap();
            let deadline = Instant::now() + Duration::from_secs(4);
            while replies.0.len() < i {
                udp.poll(now, [2; 6], &mut replies);
                assert!(Instant::now() < deadline);
            }
        }
        assert!(udp.dns.is_empty());
        udp.send(key, addr, b"lost", now).unwrap();
        udp.poll(now + DNS_IDLE, [2; 6], &mut replies);
        assert!(udp.dns.is_empty());
        assert_eq!(udp.flows.len(), MAX_FLOWS);
        udp.poll(now + IDLE, [2; 6], &mut replies);
        assert!(!udp.active());
    }
}
