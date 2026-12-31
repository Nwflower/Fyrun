#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]

use fyrun_host::net::*;
use fyrun_host::{IpcAddress, IpcStream};
use fyrun_types::VmmError;
use smoltcp::wire::{Icmpv6Packet, UdpPacket};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const A: [u8; 6] = [2, 0, 0, 0, 0, 1];
const B: [u8; 6] = [2, 0, 0, 0, 0, 2];
const ALL: [u8; 6] = [255; 6];
const WAIT: Duration = Duration::from_secs(5);
const QUERY: &[u8] = b"\0\0\0\0\0\x01\0\0\0\0\0\0\x0b_remotepair\x04_tcp\x05local\0\0\x0c\0\x01";

fn endpoint() -> IpcAddress {
    static SERIAL: AtomicUsize = AtomicUsize::new(0);
    let id = SERIAL.fetch_add(1, Ordering::Relaxed);
    let name = format!("reims-sw-{}-{id}", std::process::id());
    #[cfg(windows)]
    return IpcAddress::local(&name).unwrap();
    #[cfg(target_os = "linux")]
    {
        let dir = std::path::Path::new("../../.debug/ipc");
        std::fs::create_dir_all(dir).unwrap();
        IpcAddress::UnixSocket(dir.join(name))
    }
}

fn until(mut condition: impl FnMut() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(start.elapsed() < WAIT, "timed out waiting for switch state");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn rx(net: &HostNet) -> Vec<u8> {
    let start = Instant::now();
    loop {
        if let Some(frame) = net.receive_frame().unwrap() {
            return frame;
        }
        assert!(
            start.elapsed() < WAIT,
            "{:?} {:?}",
            net.stats(),
            net.take_error()
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn tx(net: &HostNet, frame: &[u8]) {
    assert_eq!(net.send_frame(frame).unwrap(), NetSend::Sent);
}

fn header(src: [u8; 6], dst: [u8; 6], protocol: u16) -> Vec<u8> {
    let mut frame = dst.to_vec();
    frame.extend(src);
    frame.extend(protocol.to_be_bytes());
    frame
}

fn arp(src: [u8; 6], target: Ipv4Addr) -> Vec<u8> {
    let mut frame = header(src, ALL, 0x0806);
    frame.extend([0, 1, 8, 0, 6, 4, 0, 1]);
    frame.extend(src);
    frame.extend(GUEST_IP.octets());
    frame.extend([0; 6]);
    frame.extend(target.octets());
    frame
}

#[test]
fn disconnect_during_forwarding_keeps_hub_healthy() {
    let address = endpoint();
    let hub = VirtualSwitchHub::bind(&address, false).unwrap();
    let a = SwitchPort::connect(&address, false).unwrap();
    let b = SwitchPort::connect(&address, false).unwrap();
    let c = SwitchPort::connect(&address, false).unwrap();
    let announce = arp(B, GATEWAY_IP);
    tx(&b, &announce);
    assert_eq!(rx(&a), announce);
    assert_eq!(rx(&c), announce);

    let broadcast = arp(A, DNS_IP);
    let unicast = header(A, B, 0x88b5);
    for _ in 0..64 {
        tx(&a, &broadcast);
        tx(&a, &unicast);
    }
    drop(b);
    until(|| hub.port_count() == 2);
    // After B leaves, unknown unicast can also flood to C.
    let marker = mdns6();
    tx(&a, &marker);
    let mut broadcasts = 0;
    loop {
        let frame = rx(&c);
        if frame == marker {
            break;
        }
        if frame == broadcast {
            broadcasts += 1;
        } else {
            assert_eq!(frame, unicast);
        }
    }
    assert_eq!(broadcasts, 64);
    assert_eq!(hub.take_error(), None);
}

#[test]
fn learned_unicast_is_private_and_reconnect_forgets_old_port() {
    let address = endpoint();
    let hub = VirtualSwitchHub::bind(&address, false).unwrap();
    let a = HostNet::bind(HostNetConfig {
        guest_mac: A,
        mode: NetMode::Switch {
            address: address.clone(),
            uplink_nat: false,
        },
        ..Default::default()
    })
    .unwrap();
    let b = SwitchPort::connect(&address, false).unwrap();
    let c = SwitchPort::connect(&address, false).unwrap();
    let announce = arp(B, GATEWAY_IP);
    tx(&b, &announce);
    assert_eq!(rx(&a), announce);
    assert_eq!(rx(&c), announce);
    let private = header(A, B, 0x88b5);
    let marker = arp(A, DNS_IP);
    tx(&a, &private);
    tx(&a, &marker);
    assert_eq!(rx(&b), private);
    assert_eq!(rx(&b), marker);
    // Ordered marker proves C saw no unicast and B saw no broadcast echo.
    assert_eq!(rx(&c), marker);
    assert_eq!(a.receive_frame().unwrap(), None);

    drop(b);
    until(|| hub.port_count() == 2);
    let replacement = SwitchPort::connect(&address, false).unwrap();
    tx(&a, &private);
    assert_eq!(rx(&c), private);
    assert_eq!(rx(&replacement), private);
    tx(&replacement, &announce);
    assert_eq!(rx(&a), announce);
    assert_eq!(rx(&c), announce);
    assert!(hub.take_error().is_none());
    hub.shutdown().unwrap();
    hub.shutdown().unwrap();
    assert_eq!(hub.port_count(), 0);
    until(|| !a.link_up() && !replacement.link_up() && !c.link_up());
    assert!(a.send_frame(&private).is_err());
    #[cfg(target_os = "linux")]
    if let IpcAddress::UnixSocket(path) = &address {
        assert!(!path.exists());
    }
    drop(VirtualSwitchHub::bind(&address, false).unwrap());
    drop(VirtualSwitchHub::bind(&address, false).unwrap());
}

fn ipv6(src: [u8; 6], dst: [u8; 6], target: Ipv6Addr, next: u8, mut data: Vec<u8>) -> Vec<u8> {
    let source = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, src[5].into());
    if next == 58 {
        Icmpv6Packet::new_unchecked(&mut data).fill_checksum(&source, &target);
    } else {
        UdpPacket::new_unchecked(&mut data).fill_checksum(&source.into(), &target.into());
    }
    let mut frame = header(src, dst, 0x86dd);
    frame.extend([0x60, 0, 0, 0]);
    frame.extend((data.len() as u16).to_be_bytes());
    frame.extend([next, 255]);
    frame.extend(source.octets());
    frame.extend(target.octets());
    frame.extend(data);
    frame
}

fn mdns6() -> Vec<u8> {
    let mut data = vec![0x14, 0xe9, 0x14, 0xe9];
    data.extend(((8 + QUERY.len()) as u16).to_be_bytes());
    data.extend([0, 0]);
    data.extend(QUERY);
    ipv6(
        A,
        [0x33, 0x33, 0, 0, 0, 0xfb],
        "ff02::fb".parse().unwrap(),
        17,
        data,
    )
}

#[test]
fn link_local_solicitation_advertisement_and_bonjour_are_byte_exact() {
    let address = endpoint();
    let _hub = VirtualSwitchHub::bind(&address, false).unwrap();
    let a = SwitchPort::connect(&address, false).unwrap();
    let b = SwitchPort::connect(&address, false).unwrap();
    let target = "fe80::2".parse::<Ipv6Addr>().unwrap();
    let mut ns = vec![135, 0, 0, 0, 0, 0, 0, 0];
    ns.extend(target.octets());
    ns.extend([1, 1]);
    ns.extend(A);
    let solicitation = ipv6(
        A,
        [0x33, 0x33, 0xff, 0, 0, 2],
        "ff02::1:ff00:2".parse().unwrap(),
        58,
        ns,
    );
    tx(&a, &solicitation);
    assert_eq!(rx(&b), solicitation);
    let mut na = vec![136, 0, 0, 0, 0x60, 0, 0, 0];
    na.extend(target.octets());
    na.extend([2, 1]);
    na.extend(B);
    let advertisement = ipv6(B, A, "fe80::1".parse().unwrap(), 58, na);
    tx(&b, &advertisement);
    assert_eq!(rx(&a), advertisement);
    let mut mdns4 = build_udp_ipv4_frame(
        A,
        [1, 0, 0x5e, 0, 0, 0xfb],
        GUEST_IP,
        5353,
        Ipv4Addr::new(224, 0, 0, 251),
        5353,
        QUERY,
    );
    let mut ip = smoltcp::wire::Ipv4Packet::new_checked(&mut mdns4[14..]).unwrap();
    ip.set_hop_limit(255);
    ip.fill_checksum();
    for frame in [mdns6(), mdns4, arp(A, GUEST_IP)] {
        tx(&a, &frame);
        assert_eq!(rx(&b), frame);
    }
    assert_eq!(a.receive_frame().unwrap(), None);
}

fn dhcp(mac: [u8; 6]) -> Vec<u8> {
    let mut discover = [0; 300];
    discover[..3].copy_from_slice(&[1, 1, 6]);
    discover[28..34].copy_from_slice(&mac);
    discover[236..244].copy_from_slice(&[99, 130, 83, 99, 53, 1, 1, 255]);
    build_udp_ipv4_frame(
        mac,
        ALL,
        Ipv4Addr::UNSPECIFIED,
        68,
        Ipv4Addr::BROADCAST,
        67,
        &discover,
    )
}

#[test]
fn distinct_leases_local_switching_and_two_nat_return_paths() {
    let host = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    host.set_read_timeout(Some(WAIT)).unwrap();
    let SocketAddr::V4(dns) = host.local_addr().unwrap() else {
        unreachable!()
    };
    let address = endpoint();
    let hub = VirtualSwitchHub::bind_with_dns(&address, dns).unwrap();
    let a = SwitchPort::connect(&address, true).unwrap();
    let b = SwitchPort::connect(&address, true).unwrap();
    let ip_a = a.guest_ip().unwrap();
    let ip_b = b.guest_ip().unwrap();
    assert_ne!(ip_a, ip_b);
    for (port, other, mac, ip) in [(&a, &b, A, ip_a), (&b, &a, B, ip_b)] {
        let discover = dhcp(mac);
        tx(port, &discover);
        assert_eq!(rx(other), discover);
        let offer = rx(port);
        assert_eq!(&offer[..6], &mac);
        assert_eq!(&offer[58..62], &ip.octets());
    }
    let direct = build_udp_ipv4_frame(A, B, ip_a, 1234, ip_b, 9999, b"local");
    tx(&a, &direct);
    assert_eq!(rx(&b), direct);
    tx(&a, &mdns6());
    assert_eq!(rx(&b), mdns6());
    let query = arp(A, DNS_IP);
    tx(&a, &query);
    assert_eq!(rx(&b), query);
    assert_eq!(rx(&a), build_arp_reply(&query).unwrap());

    for (port, mac, ip, remote, number) in [
        (&a, A, ip_a, DNS_IP, 53),
        (&b, B, ip_b, GATEWAY_IP, dns.port()),
    ] {
        let request = build_udp_ipv4_frame(mac, GATEWAY_MAC, ip, 40201, remote, number, QUERY);
        tx(port, &request);
        let mut bytes = [0; 512];
        let (size, sender) = host.recv_from(&mut bytes).unwrap();
        assert_eq!(&bytes[..size], QUERY);
        host.send_to(b"reply", sender).unwrap();
        let expected = build_udp_ipv4_frame(GATEWAY_MAC, mac, remote, number, ip, 40201, b"reply");
        assert_eq!(rx(port), expected);
    }
    assert_eq!(a.receive_frame().unwrap(), None);
    assert_eq!(b.receive_frame().unwrap(), None);
    assert!(hub.take_error().is_none());
    drop(hub);
    until(|| !a.link_up() && !b.link_up());
}

#[test]
fn partial_records_bad_length_and_wrong_uplink_are_isolated() {
    let address = endpoint();
    let hub = VirtualSwitchHub::bind(&address, false).unwrap();
    assert!(matches!(
        SwitchPort::connect(&address, true),
        Err(VmmError::InvalidConfig(_))
    ));
    let a = SwitchPort::connect(&address, false).unwrap();
    let mut raw = IpcStream::connect(&address, WAIT).unwrap();
    raw.set_read_timeout(Some(WAIT)).unwrap();
    raw.set_write_timeout(Some(WAIT)).unwrap();
    let mut hello = [0; 5];
    raw.read_exact(&mut hello).unwrap();
    assert_eq!(&hello, b"RVS1\0");
    raw.write_all(&[0]).unwrap();
    let b = SwitchPort::connect(&address, false).unwrap();
    let marker = arp(B, GATEWAY_IP);
    tx(&b, &marker);
    assert_eq!(rx(&a), marker);
    let record = header(A, B, 0x88b5);
    raw.write_all(&[14]).unwrap();
    raw.write_all(&record).unwrap();
    assert_eq!(rx(&b), record);
    raw.write_all(&u16::MAX.to_be_bytes()).unwrap();
    until(|| hub.port_count() == 2);
    assert!(
        matches!(hub.take_error(), Some(VmmError::Device(e)) if e.contains("invalid Ethernet length"))
    );
    let mut truncated = IpcStream::connect(&address, WAIT).unwrap();
    truncated.set_read_timeout(Some(WAIT)).unwrap();
    truncated.set_write_timeout(Some(WAIT)).unwrap();
    truncated.read_exact(&mut hello).unwrap();
    until(|| hub.port_count() == 3);
    truncated.write_all(&[0, 14, 1]).unwrap();
    drop(truncated);
    until(|| hub.port_count() == 2);
    assert!(
        matches!(hub.take_error(), Some(VmmError::Device(e)) if e.contains("partial switch record"))
    );
    tx(&a, &record);
    assert_eq!(rx(&b), record);
    assert!(a.send_frame(&[0; 13]).is_err());
    assert!(b.send_frame(&[0; 2049]).is_err());
}

#[test]
fn bridge_invalid_or_missing_is_an_error_never_nat() {
    let bridge = |interface: &str| HostNetConfig {
        mode: NetMode::Bridge {
            interface: interface.into(),
        },
        ..Default::default()
    };
    for bad in ["", "bad/name", "a\0b", "../tap", "abcdefghijklmnop"] {
        assert!(matches!(
            HostNet::bind(bridge(bad)),
            Err(VmmError::InvalidConfig(_))
        ));
    }
    #[cfg(windows)]
    let missing = "{00000000-0000-0000-0000-000000000000}";
    #[cfg(target_os = "linux")]
    let missing = "reims-missing";
    let mut config = bridge(missing);
    assert!(config.validate().is_ok());
    assert!(matches!(HostNet::bind(&config), Err(VmmError::Device(_))));
    config.port_forwards.push(PortForwardSpec {
        host_port: 0,
        guest_port: 8080,
    });
    assert!(matches!(config.validate(), Err(VmmError::InvalidConfig(_))));
}

#[test]
fn simultaneous_full_size_bursts_do_not_deadlock_the_pipe() {
    let address = endpoint();
    let hub = VirtualSwitchHub::bind(&address, false).unwrap();
    let a = SwitchPort::connect(&address, false).unwrap();
    let b = SwitchPort::connect(&address, false).unwrap();
    let packet = |src, dst, seq| {
        let mut frame = header(src, dst, 0x88b5);
        frame.resize(2048, seq);
        frame
    };
    for i in 0..128 {
        tx(&a, &packet(A, B, i));
        tx(&b, &packet(B, A, i));
    }
    for i in 0..128 {
        assert_eq!(rx(&a), packet(B, A, i));
        assert_eq!(rx(&b), packet(A, B, i));
    }
    assert_eq!(hub.dropped_frames(), 0);
    assert_eq!(hub.take_error(), None);
}

#[test]
fn non_default_lease_receives_tcp_syn_ack_without_leaking_to_peer() {
    use smoltcp::phy::ChecksumCapabilities;
    use smoltcp::wire::{IpProtocol, Ipv4Packet, Ipv4Repr, TcpPacket, TcpSeqNumber};
    let address = endpoint();
    let hub = VirtualSwitchHub::bind(&address, true).unwrap();
    let a = SwitchPort::connect(&address, true).unwrap();
    let b = SwitchPort::connect(&address, true).unwrap();
    let guest = b.guest_ip().unwrap();
    assert_ne!(guest, GUEST_IP);
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let mut frame = header(B, GATEWAY_MAC, 0x0800);
    frame.resize(54, 0);
    let mut ip = Ipv4Packet::new_unchecked(&mut frame[14..]);
    Ipv4Repr {
        src_addr: guest,
        dst_addr: GATEWAY_IP,
        next_header: IpProtocol::Tcp,
        payload_len: 20,
        hop_limit: 64,
    }
    .emit(&mut ip, &ChecksumCapabilities::default());
    let mut syn = TcpPacket::new_unchecked(ip.payload_mut());
    syn.set_header_len(20);
    syn.set_src_port(43210);
    syn.set_dst_port(listener.local_addr().unwrap().port());
    syn.set_seq_number(TcpSeqNumber(7));
    syn.set_window_len(32768);
    syn.set_syn(true);
    syn.fill_checksum(&guest.into(), &GATEWAY_IP.into());
    tx(&b, &frame);
    let response = rx(&b);
    assert_eq!(&response[..6], &B);
    let reply = Ipv4Packet::new_checked(&response[14..]).unwrap();
    assert_eq!(reply.dst_addr(), guest);
    let segment = TcpPacket::new_checked(reply.payload()).unwrap();
    assert!(segment.syn() && segment.ack());
    assert_eq!(segment.ack_number(), TcpSeqNumber(8));
    let marker = arp(B, guest);
    tx(&b, &marker);
    assert_eq!(rx(&a), marker);
    assert_eq!(hub.take_error(), None);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires two provisioned TAPs on an isolated Linux bridge"]
fn linux_bridge_forwards_real_tap_frames() {
    let open = |name: &str| {
        HostNet::bind(HostNetConfig {
            mode: NetMode::Bridge {
                interface: name.to_owned(),
            },
            ..Default::default()
        })
        .unwrap()
    };
    let a = open("reims-tap-a");
    let b = open("reims-tap-b");
    for (sender, receiver, frame) in [(&a, &b, mdns6()), (&b, &a, arp(B, GATEWAY_IP))] {
        // Bridge carrier changes are asynchronous. Ignore unrelated host DAD.
        let mut next = Instant::now();
        until(|| {
            if Instant::now() >= next {
                tx(sender, &frame);
                next = Instant::now() + Duration::from_millis(50);
            }
            receiver
                .receive_frame()
                .unwrap()
                .is_some_and(|got| got == frame)
        });
    }
    a.shutdown().unwrap();
    b.shutdown().unwrap();
    drop(open("reims-tap-a"));
}
