use super::config::*;
use smoltcp::phy::ChecksumCapabilities;
use smoltcp::wire::{
    ArpOperation, ArpPacket, ArpRepr, EthernetAddress, EthernetFrame, EthernetProtocol,
    EthernetRepr, Icmpv4Message, Icmpv4Packet, Icmpv4Repr, IpAddress, IpProtocol, Ipv4Packet,
    Ipv4Repr, UdpPacket, UdpRepr,
};
use std::net::Ipv4Addr;

/// Builds an ARP Reply Ethernet frame if `frame` is an ARP Request targeting `10.0.2.2` or `10.0.2.3`.
pub fn build_arp_reply(frame: &[u8]) -> Option<Vec<u8>> {
    let eth = EthernetFrame::new_checked(frame).ok()?;
    if eth.ethertype() != EthernetProtocol::Arp {
        return None;
    }
    let arp_pkt = ArpPacket::new_checked(eth.payload()).ok()?;
    let ArpRepr::EthernetIpv4 {
        operation: ArpOperation::Request,
        source_hardware_addr,
        source_protocol_addr,
        target_protocol_addr,
        ..
    } = ArpRepr::parse(&arp_pkt).ok()?
    else {
        return None;
    };

    if target_protocol_addr != GATEWAY_IP && target_protocol_addr != DNS_IP {
        return None;
    }

    let reply_arp = ArpRepr::EthernetIpv4 {
        operation: ArpOperation::Reply,
        source_hardware_addr: EthernetAddress(GATEWAY_MAC),
        source_protocol_addr: target_protocol_addr,
        target_hardware_addr: source_hardware_addr,
        target_protocol_addr: source_protocol_addr,
    };
    let eth_repr = EthernetRepr {
        src_addr: EthernetAddress(GATEWAY_MAC),
        dst_addr: source_hardware_addr,
        ethertype: EthernetProtocol::Arp,
    };
    let mut out = vec![0u8; eth_repr.buffer_len() + reply_arp.buffer_len()];
    let mut out_eth = EthernetFrame::new_unchecked(&mut out);
    eth_repr.emit(&mut out_eth);
    let mut out_arp = ArpPacket::new_unchecked(out_eth.payload_mut());
    reply_arp.emit(&mut out_arp);
    Some(out)
}

/// Builds an ICMPv4 Echo Reply Ethernet frame if `frame` is an Echo Request to `10.0.2.2` or `10.0.2.3`.
pub fn build_icmp_echo_reply(frame: &[u8]) -> Option<Vec<u8>> {
    let eth = EthernetFrame::new_checked(frame).ok()?;
    if eth.ethertype() != EthernetProtocol::Ipv4 {
        return None;
    }
    let ip_pkt = Ipv4Packet::new_checked(eth.payload()).ok()?;
    if ip_pkt.next_header() != IpProtocol::Icmp {
        return None;
    }
    let dst = ip_pkt.dst_addr();
    if dst != GATEWAY_IP && dst != DNS_IP {
        return None;
    }
    let icmp_pkt = Icmpv4Packet::new_checked(ip_pkt.payload()).ok()?;
    if icmp_pkt.msg_type() != Icmpv4Message::EchoRequest || icmp_pkt.msg_code() != 0 {
        return None;
    }
    let icmp_repr = Icmpv4Repr::parse(&icmp_pkt, &ChecksumCapabilities::default()).ok()?;
    let Icmpv4Repr::EchoRequest {
        ident,
        seq_no,
        data,
    } = icmp_repr
    else {
        return None;
    };

    let reply_icmp = Icmpv4Repr::EchoReply {
        ident,
        seq_no,
        data,
    };
    let reply_ip = Ipv4Repr {
        src_addr: ip_pkt.dst_addr(),
        dst_addr: ip_pkt.src_addr(),
        next_header: IpProtocol::Icmp,
        payload_len: reply_icmp.buffer_len(),
        hop_limit: 64,
    };
    let reply_eth = EthernetRepr {
        src_addr: EthernetAddress(GATEWAY_MAC),
        dst_addr: eth.src_addr(),
        ethertype: EthernetProtocol::Ipv4,
    };

    let total = reply_eth.buffer_len() + reply_ip.buffer_len() + reply_icmp.buffer_len();
    let mut out = vec![0u8; total];
    let mut out_eth = EthernetFrame::new_unchecked(&mut out);
    reply_eth.emit(&mut out_eth);
    let mut out_ip = Ipv4Packet::new_unchecked(out_eth.payload_mut());
    reply_ip.emit(&mut out_ip, &ChecksumCapabilities::default());
    let mut out_icmp = Icmpv4Packet::new_unchecked(out_ip.payload_mut());
    reply_icmp.emit(&mut out_icmp, &ChecksumCapabilities::default());
    Some(out)
}

/// Wraps a UDP payload into a complete Ethernet + IPv4 + UDP frame with valid checksums.
/// Returns an empty vector if the datagram exceeds the IPv4 length limit.
pub fn build_udp_ipv4_frame(
    src_mac: [u8; 6],
    dst_mac: [u8; 6],
    src_ip: Ipv4Addr,
    src_port: u16,
    dst_ip: Ipv4Addr,
    dst_port: u16,
    payload: &[u8],
) -> Vec<u8> {
    // An IPv4 length field cannot represent more than 65,507 UDP payload bytes.
    if payload.len() > 65_507 {
        return Vec::new();
    }
    let udp_repr = UdpRepr { src_port, dst_port };
    let udp_len = udp_repr.header_len() + payload.len();
    let ip_repr = Ipv4Repr {
        src_addr: src_ip,
        dst_addr: dst_ip,
        next_header: IpProtocol::Udp,
        payload_len: udp_len,
        hop_limit: 64,
    };
    let eth_repr = EthernetRepr {
        src_addr: EthernetAddress(src_mac),
        dst_addr: EthernetAddress(dst_mac),
        ethertype: EthernetProtocol::Ipv4,
    };

    let total = eth_repr.buffer_len() + ip_repr.buffer_len() + udp_len;
    let mut out = vec![0u8; total];
    let mut out_eth = EthernetFrame::new_unchecked(&mut out);
    eth_repr.emit(&mut out_eth);
    let mut out_ip = Ipv4Packet::new_unchecked(out_eth.payload_mut());
    ip_repr.emit(&mut out_ip, &ChecksumCapabilities::default());
    let mut out_udp = UdpPacket::new_unchecked(out_ip.payload_mut());
    udp_repr.emit(
        &mut out_udp,
        &IpAddress::Ipv4(ip_repr.src_addr),
        &IpAddress::Ipv4(ip_repr.dst_addr),
        payload.len(),
        |buf| buf.copy_from_slice(payload),
        &ChecksumCapabilities::default(),
    );
    out
}

/// Processes a guest DHCPv4 request (`DHCPDISCOVER` -> `DHCPOFFER`, `DHCPREQUEST` -> `DHCPACK`)
/// and returns the complete reply Ethernet frame if applicable.
pub fn build_dhcp_reply(frame: &[u8]) -> Option<Vec<u8>> {
    dhcp_reply(frame, GUEST_IP)
}

pub(super) fn dhcp_reply(frame: &[u8], guest_ip: Ipv4Addr) -> Option<Vec<u8>> {
    const DHCP_MAGIC: [u8; 4] = [99, 130, 83, 99];
    const DHCP_DISCOVER: u8 = 1;
    const DHCP_OFFER: u8 = 2;
    const DHCP_REQUEST: u8 = 3;
    const DHCP_ACK: u8 = 5;

    let eth = EthernetFrame::new_checked(frame).ok()?;
    if eth.ethertype() != EthernetProtocol::Ipv4 {
        return None;
    }
    let ip_pkt = Ipv4Packet::new_checked(eth.payload()).ok()?;
    if ip_pkt.next_header() != IpProtocol::Udp {
        return None;
    }
    let udp_pkt = UdpPacket::new_checked(ip_pkt.payload()).ok()?;
    if udp_pkt.src_port() != 68 || udp_pkt.dst_port() != 67 {
        return None;
    }
    let req = udp_pkt.payload();
    if req.len() < 240 || req[0] != 1 || req[1] != 1 || req[2] != 6 || req[236..240] != DHCP_MAGIC {
        return None;
    }

    // Parse Option 53 (DHCP Message Type).
    let mut msg_type = None;
    let mut pos = 240usize;
    while pos < req.len() {
        let opt = req[pos];
        if opt == 255 {
            break;
        }
        if opt == 0 {
            pos += 1;
            continue;
        }
        if pos + 1 >= req.len() {
            break;
        }
        let len = usize::from(req[pos + 1]);
        if pos + 2 + len > req.len() {
            break;
        }
        if opt == 53 && len == 1 {
            msg_type = Some(req[pos + 2]);
        }
        pos += 2 + len;
    }

    let reply_type = match msg_type {
        Some(DHCP_DISCOVER) => DHCP_OFFER,
        Some(DHCP_REQUEST) => DHCP_ACK,
        _ => return None,
    };

    let flags = u16::from_be_bytes([req[10], req[11]]);
    let broadcast = (flags & 0x8000) != 0;
    let mut chaddr = [0u8; 6];
    chaddr.copy_from_slice(&req[28..34]);

    let mut reply = vec![0u8; 300];
    reply[0] = 2; // BOOTREPLY
    reply[1] = 1; // Ethernet
    reply[2] = 6; // MAC len
    reply[3] = 0; // hops
    reply[4..8].copy_from_slice(&req[4..8]); // xid
    reply[10..12].copy_from_slice(&req[10..12]); // flags
    reply[16..20].copy_from_slice(&guest_ip.octets()); // yiaddr
    reply[20..24].copy_from_slice(&GATEWAY_IP.octets()); // siaddr
    reply[28..44].copy_from_slice(&req[28..44]); // chaddr
    reply[236..240].copy_from_slice(&DHCP_MAGIC);

    let mut w = 240usize;
    // Option 53: DHCP Message Type
    reply[w..w + 3].copy_from_slice(&[53, 1, reply_type]);
    w += 3;
    // Option 54: Server Identifier
    reply[w..w + 2].copy_from_slice(&[54, 4]);
    reply[w + 2..w + 6].copy_from_slice(&GATEWAY_IP.octets());
    w += 6;
    // Option 51: Lease Time
    reply[w..w + 2].copy_from_slice(&[51, 4]);
    reply[w + 2..w + 6].copy_from_slice(&DHCP_LEASE_SECS.to_be_bytes());
    w += 6;
    // Option 1: Subnet Mask
    reply[w..w + 2].copy_from_slice(&[1, 4]);
    reply[w + 2..w + 6].copy_from_slice(&SUBNET_MASK.octets());
    w += 6;
    // Option 3: Router
    reply[w..w + 2].copy_from_slice(&[3, 4]);
    reply[w + 2..w + 6].copy_from_slice(&GATEWAY_IP.octets());
    w += 6;
    // Option 6: DNS Server
    reply[w..w + 2].copy_from_slice(&[6, 4]);
    reply[w + 2..w + 6].copy_from_slice(&DNS_IP.octets());
    w += 6;
    // End option
    reply[w] = 255;

    let (dst_mac, dst_ip) = if broadcast {
        ([0xFF; 6], Ipv4Addr::BROADCAST)
    } else {
        (chaddr, guest_ip)
    };

    Some(build_udp_ipv4_frame(
        GATEWAY_MAC,
        dst_mac,
        GATEWAY_IP,
        67,
        dst_ip,
        68,
        &reply,
    ))
}
