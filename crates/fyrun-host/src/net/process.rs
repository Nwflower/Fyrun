use super::worker::{Link, Worker};
use super::{
    DNS_IP, GATEWAY_IP, GUEST_IP, build_arp_reply, build_icmp_echo_reply, packets::dhcp_reply,
};
use fyrun_types::VmmError;
use smoltcp::phy::ChecksumCapabilities;
use smoltcp::time::Instant as SmolInstant;
use smoltcp::wire::{
    EthernetFrame, EthernetProtocol, IpProtocol, Ipv4Packet, Ipv4Repr, TcpPacket, TcpRepr,
    UdpPacket, UdpRepr,
};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::Instant;

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub(super) struct Flow {
    pub guest_ip: Ipv4Addr,
    pub guest_port: u16,
    pub remote_ip: Ipv4Addr,
    pub remote_port: u16,
}

impl Flow {
    pub fn trace_gateway(self, event: &str) {
        use std::sync::LazyLock;
        use std::sync::atomic::{AtomicUsize, Ordering};
        static ENABLED: LazyLock<bool> =
            LazyLock::new(|| std::env::var("FYRUN_NET_TRACE").as_deref() == Ok("1"));
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        if self.remote_ip == GATEWAY_IP && *ENABLED && COUNT.fetch_add(1, Ordering::Relaxed) < 256 {
            eprintln!(
                "nat gateway {} -> {} {event}",
                self.guest_port, self.remote_port
            );
        }
    }

    pub fn target(self, dns: SocketAddrV4) -> Option<SocketAddrV4> {
        let ip = self.remote_ip;
        if ip.is_unspecified()
            || ip.is_broadcast()
            || ip.is_multicast()
            || ip == GUEST_IP
            || ip == self.guest_ip
            || ip == Ipv4Addr::new(10, 0, 2, 255)
            || self.remote_port == 0
        {
            return None;
        }
        if ip == DNS_IP && self.remote_port == 53 {
            return Some(dns);
        }
        let host = if ip == GATEWAY_IP {
            Ipv4Addr::LOCALHOST
        } else {
            ip
        };
        Some(SocketAddrV4::new(host, self.remote_port))
    }
}

impl Worker {
    pub fn process(
        &mut self,
        frame: Vec<u8>,
        now: Instant,
        time: SmolInstant,
        link: &mut dyn Link,
    ) {
        let Ok(eth) = EthernetFrame::new_checked(frame.as_slice()) else {
            return;
        };
        match eth.ethertype() {
            // AnyIP must never reply to the guest's own address probe.
            EthernetProtocol::Arp => {
                if let Some(reply) = build_arp_reply(&frame) {
                    link.emit(reply);
                }
                return;
            }
            EthernetProtocol::Ipv4 => {}
            _ => return,
        }
        let Ok(ip) = Ipv4Packet::new_checked(eth.payload()) else {
            return;
        };
        let caps = ChecksumCapabilities::default();
        if Ipv4Repr::parse(&ip, &caps).is_err() {
            return;
        }
        let flow = |guest_port, remote_port| Flow {
            guest_ip: ip.src_addr(),
            guest_port,
            remote_ip: ip.dst_addr(),
            remote_port,
        };
        match ip.next_header() {
            IpProtocol::Icmp => {
                if let Some(reply) = build_icmp_echo_reply(&frame) {
                    link.emit(reply);
                }
            }
            IpProtocol::Udp => {
                let Ok(udp) = UdpPacket::new_checked(ip.payload()) else {
                    return;
                };
                if UdpRepr::parse(&udp, &ip.src_addr().into(), &ip.dst_addr().into(), &caps)
                    .is_err()
                {
                    return;
                }
                if udp.src_port() == 68
                    && udp.dst_port() == 67
                    && let Some(reply) = dhcp_reply(&frame, self.guest_ip)
                {
                    link.emit(reply);
                    return;
                }
                let key = flow(udp.src_port(), udp.dst_port());
                if let Some(target) = key.target(self.dns) {
                    if key.guest_ip == self.guest_ip && eth.dst_addr().0 == super::GATEWAY_MAC {
                        self.observe_peer(eth.src_addr().0, time, link);
                    }
                    if let Err(e) = self.udp.send(key, target, udp.payload(), now) {
                        link.error(VmmError::Device(format!("send UDP {key:?}: {e}")));
                    }
                }
            }
            IpProtocol::Tcp => {
                let Ok(tcp) = TcpPacket::new_checked(ip.payload()) else {
                    return;
                };
                let key = flow(tcp.src_port(), tcp.dst_port());
                if tcp.syn() || tcp.rst() {
                    // Validate before attempting or cancelling any host connection.
                    if TcpRepr::parse(&tcp, &ip.src_addr().into(), &ip.dst_addr().into(), &caps)
                        .is_err()
                    {
                        key.trace_gateway("invalid TCP header or checksum");
                        return;
                    }
                    if tcp.rst() && self.tcp.cancel_pending(key) {
                        return;
                    }
                    if tcp.syn()
                        && !tcp.ack()
                        && let Some(target) = key.target(self.dns)
                    {
                        if key.guest_ip == self.guest_ip && eth.dst_addr().0 == super::GATEWAY_MAC {
                            self.observe_peer(eth.src_addr().0, time, link);
                        }
                        key.trace_gateway("validated SYN");
                        self.tcp.syn(key, target, frame, time, link);
                        return;
                    }
                }
                self.tcp.segment(key, frame, time, link);
            }
            _ => {}
        }
    }
}
