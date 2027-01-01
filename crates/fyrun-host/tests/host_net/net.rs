#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
use fyrun_host::net::*;
use smoltcp::phy::ChecksumCapabilities;
use smoltcp::wire::*;
use std::net::{Ipv4Addr, TcpListener, TcpStream, UdpSocket};
use std::thread;
use std::time::{Duration, Instant};

#[test]
fn parses_port_forward_and_enforces_loopback_only() {
    assert_eq!(
        PortForwardSpec::parse("8080:80").unwrap(),
        PortForwardSpec {
            host_port: 8080,
            guest_port: 80
        }
    );
    assert_eq!(
        PortForwardSpec::parse("127.0.0.1:0:8080").unwrap(),
        PortForwardSpec {
            host_port: 0,
            guest_port: 8080
        }
    );
    assert!(PortForwardSpec::parse("0.0.0.0:8080:80").is_err());
    assert!(PortForwardSpec::parse("192.168.1.10:8080:80").is_err());
    assert!(PortForwardSpec::parse("127.0.0.1:8080:0").is_err());
    assert!(PortForwardSpec::parse("bad").is_err());
}

#[test]
fn parses_valid_unicast_mac_and_rejects_multicast() {
    assert_eq!(
        parse_mac("52:54:00:aa:bb:cc").unwrap(),
        [0x52, 0x54, 0x00, 0xAA, 0xBB, 0xCC]
    );
    assert!(parse_mac("01:00:5e:00:00:01").is_err()); // multicast
    assert!(parse_mac("00:00:00:00:00:00").is_err()); // zero
    assert!(parse_mac("52:54:00:aa:bb").is_err());
}

#[test]
fn arp_responder_replies_for_gateway_and_dns_only() {
    let make_arp_req = |target: Ipv4Addr| {
        let req = ArpRepr::EthernetIpv4 {
            operation: ArpOperation::Request,
            source_hardware_addr: EthernetAddress(DEFAULT_GUEST_MAC),
            source_protocol_addr: GUEST_IP,
            target_hardware_addr: EthernetAddress([0; 6]),
            target_protocol_addr: target,
        };
        let eth = EthernetRepr {
            src_addr: EthernetAddress(DEFAULT_GUEST_MAC),
            dst_addr: EthernetAddress([0xFF; 6]),
            ethertype: EthernetProtocol::Arp,
        };
        let mut buf = vec![0u8; eth.buffer_len() + req.buffer_len()];
        let mut f = EthernetFrame::new_unchecked(&mut buf);
        eth.emit(&mut f);
        let mut a = ArpPacket::new_unchecked(f.payload_mut());
        req.emit(&mut a);
        buf
    };

    let reply_gw = build_arp_reply(&make_arp_req(GATEWAY_IP)).expect("expected ARP reply");
    let eth = EthernetFrame::new_checked(&reply_gw).unwrap();
    assert_eq!(eth.src_addr().0, GATEWAY_MAC);
    assert_eq!(eth.dst_addr().0, DEFAULT_GUEST_MAC);
    let arp = ArpRepr::parse(&ArpPacket::new_checked(eth.payload()).unwrap()).unwrap();
    match arp {
        ArpRepr::EthernetIpv4 {
            operation,
            source_hardware_addr,
            source_protocol_addr,
            target_hardware_addr,
            target_protocol_addr,
        } => {
            assert_eq!(operation, ArpOperation::Reply);
            assert_eq!(source_hardware_addr.0, GATEWAY_MAC);
            assert_eq!(source_protocol_addr, GATEWAY_IP);
            assert_eq!(target_hardware_addr.0, DEFAULT_GUEST_MAC);
            assert_eq!(target_protocol_addr, GUEST_IP);
        }
        _ => panic!("unexpected ARP representation"),
    }

    assert!(build_arp_reply(&make_arp_req(DNS_IP)).is_some());
    // Must NOT spoof ARP for guest's own IP (DAD).
    assert!(build_arp_reply(&make_arp_req(GUEST_IP)).is_none());
}

fn dhcp_request(msg_type: u8, broadcast: bool) -> Vec<u8> {
    let mut bootp = vec![0u8; 300];
    bootp[0] = 1; // BOOTREQUEST
    bootp[1] = 1;
    bootp[2] = 6;
    if broadcast {
        bootp[10] = 128;
    }
    bootp[4..8].copy_from_slice(&0x1234_5678u32.to_be_bytes());
    bootp[28..34].copy_from_slice(&DEFAULT_GUEST_MAC);
    bootp[236..240].copy_from_slice(&[99, 130, 83, 99]);
    bootp[240..244].copy_from_slice(&[53, 1, msg_type, 255]);
    build_udp_ipv4_frame(
        DEFAULT_GUEST_MAC,
        [0xFF; 6],
        Ipv4Addr::UNSPECIFIED,
        68,
        Ipv4Addr::BROADCAST,
        67,
        &bootp,
    )
}

#[test]
fn dhcp_server_builds_offer_and_ack() {
    for (req_type, exp_reply) in [(1u8, 2u8), (3u8, 5u8)] {
        let reply_frame =
            build_dhcp_reply(&dhcp_request(req_type, false)).expect("expected DHCP reply");
        let eth = EthernetFrame::new_checked(&reply_frame).unwrap();
        let ip = Ipv4Packet::new_checked(eth.payload()).unwrap();
        assert_eq!(ip.src_addr(), GATEWAY_IP);
        assert!(ip.verify_checksum());
        let udp = UdpPacket::new_checked(ip.payload()).unwrap();
        assert_eq!(udp.src_port(), 67);
        assert_eq!(udp.dst_port(), 68);
        let p = udp.payload();
        assert_eq!(p[0], 2); // BOOTREPLY
        assert_eq!(&p[4..8], &0x1234_5678u32.to_be_bytes());
        assert_eq!(&p[16..20], &GUEST_IP.octets());
        assert_eq!(&p[240..243], &[53, 1, exp_reply]);
    }
}

#[test]
fn icmp_responder_answers_echo_request_to_gateway() {
    let payload = b"reims-ping";
    let req_icmp = Icmpv4Repr::EchoRequest {
        ident: 0x1337,
        seq_no: 7,
        data: payload,
    };
    let req_ip = Ipv4Repr {
        src_addr: GUEST_IP,
        dst_addr: GATEWAY_IP,
        next_header: IpProtocol::Icmp,
        payload_len: req_icmp.buffer_len(),
        hop_limit: 64,
    };
    let req_eth = EthernetRepr {
        src_addr: EthernetAddress(DEFAULT_GUEST_MAC),
        dst_addr: EthernetAddress(GATEWAY_MAC),
        ethertype: EthernetProtocol::Ipv4,
    };
    let mut frame = vec![0u8; req_eth.buffer_len() + req_ip.buffer_len() + req_icmp.buffer_len()];
    let mut e = EthernetFrame::new_unchecked(&mut frame);
    req_eth.emit(&mut e);
    let mut ip = Ipv4Packet::new_unchecked(e.payload_mut());
    req_ip.emit(&mut ip, &ChecksumCapabilities::default());
    let mut icmp = Icmpv4Packet::new_unchecked(ip.payload_mut());
    req_icmp.emit(&mut icmp, &ChecksumCapabilities::default());

    let reply = build_icmp_echo_reply(&frame).expect("expected ICMP echo reply");
    let reth = EthernetFrame::new_checked(&reply).unwrap();
    let rip = Ipv4Packet::new_checked(reth.payload()).unwrap();
    assert_eq!(rip.src_addr(), GATEWAY_IP);
    assert_eq!(rip.dst_addr(), GUEST_IP);
    let ricmp = Icmpv4Packet::new_checked(rip.payload()).unwrap();
    let parsed = Icmpv4Repr::parse(&ricmp, &ChecksumCapabilities::default()).unwrap();
    assert_eq!(
        parsed,
        Icmpv4Repr::EchoReply {
            ident: 0x1337,
            seq_no: 7,
            data: payload
        }
    );
}

const WAIT: Duration = Duration::from_secs(4);
const CUSTOM: [u8; 6] = [2, 3, 4, 5, 6, 7];

fn receive(net: &HostNet) -> Vec<u8> {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(frame) = net.receive_frame().unwrap() {
            return frame;
        }
        assert!(
            Instant::now() < deadline,
            "RX timeout: {:?} {:?}",
            net.stats(),
            net.take_error()
        );
        thread::sleep(Duration::from_millis(1));
    }
}

fn forwarding() -> PreparedNetStack {
    PreparedNetStack::bind(&NetConfig {
        guest_mac: CUSTOM,
        port_forwards: vec![PortForwardSpec::parse("127.0.0.1:0:8022").unwrap()],
    })
    .unwrap()
}

fn tcp_reply(frame: &[u8]) -> TcpPacket<&[u8]> {
    let eth = EthernetFrame::new_checked(frame).unwrap();
    assert_eq!(eth.src_addr().0, GATEWAY_MAC);
    let ip = Ipv4Packet::new_checked(eth.payload()).unwrap();
    assert!(ip.verify_checksum());
    assert_eq!((ip.src_addr(), ip.dst_addr()), (GATEWAY_IP, GUEST_IP));
    assert_eq!(ip.next_header(), IpProtocol::Tcp);
    let tcp = TcpPacket::new_checked(ip.payload()).unwrap();
    assert!(tcp.verify_checksum(&GATEWAY_IP.into(), &GUEST_IP.into()));
    tcp
}

#[test]
fn port_forward_emits_syn_before_guest_traffic() {
    let stack = forwarding();
    let bound = stack.bound_forwards.clone();
    assert_eq!(bound[0].guest, 8022);
    assert_ne!(bound[0].host, "127.0.0.1:0");
    let net = stack.spawn().unwrap();
    assert_eq!(net.bound_forwards(), bound);
    let _client = TcpStream::connect(&bound[0].host).unwrap();
    let frame = receive(&net);
    assert_eq!(&frame[..6], &CUSTOM);
    let syn = tcp_reply(&frame);
    assert!(syn.syn() && !syn.ack());
    assert_eq!(syn.dst_port(), 8022);
    net.shutdown().unwrap();
}

fn guest_segment(port: u16, ack: Option<TcpSeqNumber>, data: &[u8]) -> Vec<u8> {
    let mut frame = vec![0; 54 + data.len()];
    let mut eth = EthernetFrame::new_unchecked(&mut frame);
    eth.set_src_addr(EthernetAddress(DEFAULT_GUEST_MAC));
    eth.set_dst_addr(EthernetAddress(GATEWAY_MAC));
    eth.set_ethertype(EthernetProtocol::Ipv4);
    let mut ip = Ipv4Packet::new_unchecked(eth.payload_mut());
    Ipv4Repr {
        src_addr: GUEST_IP,
        dst_addr: GATEWAY_IP,
        next_header: IpProtocol::Tcp,
        payload_len: 20 + data.len(),
        hop_limit: 64,
    }
    .emit(&mut ip, &ChecksumCapabilities::default());
    let mut tcp = TcpPacket::new_unchecked(ip.payload_mut());
    tcp.set_header_len(20);
    tcp.set_src_port(32123);
    tcp.set_dst_port(port);
    tcp.set_window_len(32768);
    if let Some(number) = ack {
        tcp.set_ack(true);
        tcp.set_ack_number(number);
        tcp.set_seq_number(TcpSeqNumber(101));
        tcp.set_fin(true);
    } else {
        tcp.set_syn(true);
        tcp.set_seq_number(TcpSeqNumber(100));
    }
    tcp.payload_mut().copy_from_slice(data);
    tcp.fill_checksum(&GUEST_IP.into(), &GATEWAY_IP.into());
    frame
}

#[test]
fn nat_tcp_replies_follow_zero_source_on_the_private_guest_link() {
    use std::io::Read;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let net = HostNet::bind(&NetConfig::default()).unwrap();
    let mac = [0x52, 0x54, 0, 0x3c, 0xce, 0x59];
    net.set_mac(mac).unwrap();
    let mut syn = guest_segment(port, None, &[]);
    syn[6..12].fill(0);
    net.send_frame(&syn).unwrap();
    let frame = receive(&net);
    let reply = tcp_reply(&frame);
    assert!(reply.syn() && reply.ack());
    assert_eq!(&frame[..6], &[0; 6]);
    let mut request = guest_segment(
        port,
        Some(reply.seq_number() + 1),
        b"GET / HTTP/1.0\r\n\r\n",
    );
    request[6..12].fill(0);
    net.send_frame(&request).unwrap();
    listener.set_nonblocking(true).unwrap();
    let (mut stream, _) = listener.accept().unwrap();
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let mut received = Vec::new();
    stream.read_to_end(&mut received).unwrap();
    assert_eq!(received, b"GET / HTTP/1.0\r\n\r\n");
    assert!(net.set_mac([0; 6]).is_err());
}

#[test]
fn outbound_tcp_syn_ack_and_half_close_relay() {
    use std::io::{Read, Write};
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let net = HostNet::bind(&NetConfig::default()).unwrap();
    let syn = guest_segment(port, None, &[]);
    assert_eq!(net.send_frame(&syn).unwrap(), NetSend::Sent);
    let frame = receive(&net);
    let reply = tcp_reply(&frame);
    assert!(reply.syn() && reply.ack());
    assert_eq!(reply.ack_number(), TcpSeqNumber(101));
    assert_eq!((reply.src_port(), reply.dst_port()), (port, 32123));
    listener.set_nonblocking(true).unwrap();
    let (mut stream, _) = listener.accept().unwrap();
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let data = guest_segment(port, Some(reply.seq_number() + 1), b"request");
    assert_eq!(net.send_frame(&data).unwrap(), NetSend::Sent);
    let mut request = Vec::new();
    stream.read_to_end(&mut request).unwrap();
    assert_eq!(request, b"request");
    stream.write_all(b"reply").unwrap();
    let mut response = Vec::new();
    for _ in 0..5 {
        let frame = receive(&net);
        response.extend_from_slice(tcp_reply(&frame).payload());
        if response.len() >= 5 {
            break;
        }
    }
    assert_eq!(response, b"reply");
    assert_eq!(net.take_error(), None);
    net.shutdown().unwrap();
}

#[test]
fn udp_nat_rewrites_addresses_and_obeys_mac_update() {
    let peer = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    peer.set_read_timeout(Some(WAIT)).unwrap();
    let port = peer.local_addr().unwrap().port();
    let net = HostNet::bind(&NetConfig::default()).unwrap();
    net.set_mac(CUSTOM).unwrap();
    let frame = build_udp_ipv4_frame(
        DEFAULT_GUEST_MAC,
        GATEWAY_MAC,
        GUEST_IP,
        54321,
        GATEWAY_IP,
        port,
        b"echo",
    );
    assert_eq!(net.send_frame(&frame).unwrap(), NetSend::Sent);
    let mut data = [0; 16];
    let (n, addr) = peer.recv_from(&mut data).unwrap();
    assert_eq!(&data[..n], b"echo");
    peer.send_to(&data[..n], addr).unwrap();
    let frame = receive(&net);
    assert_eq!(&frame[..6], &CUSTOM);
    let ip = Ipv4Packet::new_checked(&frame[14..]).unwrap();
    assert!(ip.verify_checksum());
    assert_eq!((ip.src_addr(), ip.dst_addr()), (GATEWAY_IP, GUEST_IP));
    let udp = UdpPacket::new_checked(ip.payload()).unwrap();
    assert!(udp.verify_checksum(&GATEWAY_IP.into(), &GUEST_IP.into()));
    assert_eq!((udp.src_port(), udp.dst_port()), (port, 54321));
    assert_eq!(udp.payload(), b"echo");
    peer.send_to(&[1; 2010], addr).unwrap();
    let deadline = Instant::now() + WAIT;
    while net.stats().errors == 0 {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
    assert!(net.take_error().is_some());
    assert_eq!(net.take_error(), None);
    assert_eq!(net.receive_frame().unwrap(), None);
}

#[test]
fn concurrent_producers_encounter_backpressure() {
    let net = HostNet::bind(&NetConfig::default()).unwrap();
    assert_eq!(net.receive_frame().unwrap(), None);
    let barrier = std::sync::Barrier::new(4);
    let frame = dhcp_request(1, false);
    thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                barrier.wait();
                for _ in 0..2048 {
                    net.send_frame(&frame).unwrap();
                }
            });
        }
    });
    let s = net.stats();
    assert_eq!(s.tx_frames + s.tx_would_block, 8192);
    assert!(s.tx_frames > 0 && s.tx_would_block > 0);
    assert!(!receive(&net).is_empty());
}

#[test]
fn shutdown_and_last_drop_release_listener() {
    fn assert_traits<T: Send + Sync + Clone>() {}
    assert_traits::<HostNet>();
    let dns = discover_host_dns();
    assert!(!dns.ip().is_unspecified());
    assert_eq!(dns.port(), 53);
    for explicit in [false, true] {
        let net = forwarding().spawn().unwrap();
        let addr = net.bound_forwards()[0].host.clone();
        drop(net.clone());
        assert!(net.link_up());
        assert!(net.set_mac([0; 6]).is_err());
        assert!(net.set_mac([1; 6]).is_err());
        assert!(net.send_frame(&[0; 2049]).is_err());
        assert!(TcpListener::bind(&addr).is_err());
        if explicit {
            thread::scope(|s| {
                s.spawn(|| net.shutdown().unwrap());
                net.shutdown().unwrap();
            });
            net.shutdown().unwrap();
            assert!(!net.link_up());
            assert!(net.send_frame(&[0; 14]).is_err());
            assert!(net.receive_frame().is_err());
            assert!(net.set_mac(CUSTOM).is_err());
        }
        drop(net);
        drop(TcpListener::bind(&addr).unwrap());
    }
}

#[test]
fn legacy_worker_delivers_reply_then_stops_on_channel_close() {
    use std::sync::{Arc, atomic::AtomicBool, mpsc};
    let (tx, rx) = mpsc::channel();
    let frame = dhcp_request(1, true);
    let reply = build_dhcp_reply(&frame).unwrap();
    assert_eq!(&reply[..6], &[255; 6]);
    tx.send(frame).unwrap();
    drop(tx);
    let mut frames = Vec::new();
    forwarding().run_worker(
        rx,
        |frame| frames.push(frame),
        Arc::new(AtomicBool::new(false)),
    );
    assert_eq!(frames, vec![reply]);
}

#[test]
fn refused_dial_resets_guest_and_reports_error() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let net = HostNet::bind(&NetConfig::default()).unwrap();
    net.send_frame(&guest_segment(port, None, &[])).unwrap();
    assert!(tcp_reply(&receive(&net)).rst());
    assert!(net.take_error().is_some());
}

#[test]
fn nat_refused_syn_tracks_zero_then_configured_mac() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let net = HostNet::bind(&NetConfig::default()).unwrap();
    net.set_mac(CUSTOM).unwrap();
    for src in [[0; 6], CUSTOM] {
        let mut syn = guest_segment(port, None, &[]);
        syn[6..12].copy_from_slice(&src);
        net.send_frame(&syn).unwrap();
        let frame = receive(&net);
        assert!(tcp_reply(&frame).rst());
        assert_eq!(&frame[..6], &src);
    }
}
