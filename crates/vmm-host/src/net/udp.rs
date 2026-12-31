use super::process::Flow;
use super::queue::MAX_FRAME;
use super::worker::Link;
use super::{GATEWAY_MAC, build_udp_ipv4_frame};
use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::time::{Duration, Instant};
use vmm_contracts::VmmError;

const MAX_FLOWS: usize = 64;
const IDLE: Duration = Duration::from_secs(60);

struct Mapping {
    socket: UdpSocket,
    last_active: Instant,
}

pub(super) struct Udp {
    flows: HashMap<Flow, Mapping>,
    // Keep the entire datagram to detect oversize replies without truncating them.
    buf: Vec<u8>,
}

impl Udp {
    pub fn new() -> Self {
        Self {
            flows: HashMap::new(),
            buf: vec![0; 65_535],
        }
    }

    pub fn active(&self) -> bool {
        !self.flows.is_empty()
    }

    pub fn send(
        &mut self,
        key: Flow,
        target: SocketAddrV4,
        data: &[u8],
        now: Instant,
    ) -> io::Result<()> {
        let count = self.flows.len();
        let mapping = match self.flows.entry(key) {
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
                })
            }
        };
        if mapping.socket.send(data)? != data.len() {
            return Err(io::Error::other("short UDP send"));
        }
        mapping.last_active = now;
        Ok(())
    }

    pub fn poll(&mut self, now: Instant, mac: [u8; 6], link: &mut dyn Link) {
        self.flows.retain(|key, flow| {
            // Bound work even if one peer is continuously sending datagrams.
            for _ in 0..16 {
                match flow.socket.recv(&mut self.buf) {
                    Ok(n) => {
                        flow.last_active = now;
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
            now.duration_since(flow.last_active) < IDLE
        });
    }
}
