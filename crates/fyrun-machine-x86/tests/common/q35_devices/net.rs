use super::*;
use fyrun_devices::{PciSlot::VirtioNet as NET, virtio::VirtioPci};
use fyrun_host::net::{HostNetConfig, NetMode, VirtualSwitchHub};
use fyrun_machine_x86::HostNetBackend;
use fyrun_types::Gpa;
use std::{
    net::Ipv6Addr,
    sync::Arc,
    time::{Duration, Instant},
};

const A: [u8; 6] = [2, 0, 0, 0, 0, 1];
const B: [u8; 6] = [2, 0, 0, 0, 0, 2];

fn node(hub: &IpcAddress, mac: [u8; 6]) -> (Machine, Arc<VirtioPci>) {
    let (mut m, _) = machine();
    let backend = HostNetBackend::start(HostNetConfig {
        guest_mac: mac,
        mode: NetMode::Switch {
            address: hub.clone(),
            uplink_nat: false,
        },
        ..Default::default()
    })
    .unwrap();
    let net = m.attach_virtio_net(Arc::new(backend), mac).unwrap();
    queue::setup(&m, NET, 1 << 5, 2);
    (m, net)
}

fn udp6(src: [u8; 6], dst: [u8; 6], from: &str, to: &str, payload: &[u8]) -> Vec<u8> {
    let mut frame = dst.to_vec();
    frame.extend(src);
    frame.extend([0x86, 0xdd, 0x60, 0, 0, 0]);
    let len = (8 + payload.len()) as u16;
    frame.extend(len.to_be_bytes());
    frame.extend([17, 255]);
    frame.extend(from.parse::<Ipv6Addr>().unwrap().octets());
    frame.extend(to.parse::<Ipv6Addr>().unwrap().octets());
    frame.extend([0x14, 0xe9, 0x14, 0xe9]);
    frame.extend(len.to_be_bytes());
    frame.extend([0, 0]);
    frame.extend(payload);
    let mut sum = u32::from(len) + 17;
    for pair in frame[22..].chunks(2) {
        sum += u32::from(u16::from_be_bytes([
            pair[0],
            pair.get(1).copied().unwrap_or(0),
        ]));
    }
    while sum > 65535 {
        sum = (sum & 65535) + (sum >> 16);
    }
    let check = !(sum as u16);
    frame[60..62].copy_from_slice(&if check == 0 { u16::MAX } else { check }.to_be_bytes());
    frame
}

fn deliver(src: &Machine, dst: &Machine, rx: &VirtioPci, frame: Vec<u8>) {
    let d = queue::desc(NET);
    dma(
        dst,
        d,
        [OUTPUT as u32, 0, 2048, 2]
            .map(u32::to_le_bytes)
            .as_flattened(),
    );
    dma(dst, d + 0x402, &1u16.to_le_bytes());
    queue::put(
        dst,
        base(NET) + fyrun_devices::virtio::NOTIFY,
        &0u16.to_le_bytes(),
    );
    let mut packet = vec![0; 12];
    packet.extend(&frame);
    chain(src, NET, 1, &packet, 0);
    let start = Instant::now();
    while dst.memory().load_u16_atomic(Gpa(d + 0x802)).unwrap() == 0 {
        assert!(start.elapsed() < WAIT);
        rx.poll().unwrap();
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(
        u32::from_le_bytes(bytes(dst, d + 0x808)),
        packet.len() as u32
    );
    let mut received = vec![0; frame.len()];
    dst.memory()
        .read_gpa(Gpa(OUTPUT + 12), &mut received)
        .unwrap();
    assert_eq!(received, frame);
}

pub fn switch_delivers_ipv6_link_local_and_mdns_between_q35_guests() {
    let addr = address("switch");
    let hub = VirtualSwitchHub::bind(&addr, false).unwrap();
    let (a, rx_a) = node(&addr, A);
    let (b, rx_b) = node(&addr, B);
    let start = Instant::now();
    while hub.port_count() != 2 {
        assert!(start.elapsed() < WAIT);
        std::thread::sleep(Duration::from_millis(1));
    }
    let query = b"\0\0\0\0\0\x01\0\0\0\0\0\0\x0b_remotepair\x04_tcp\x05local\0\0\x0c\0\x01";
    deliver(
        &a,
        &b,
        &rx_b,
        udp6(A, [0x33, 0x33, 0, 0, 0, 0xfb], "fe80::1", "ff02::fb", query),
    );
    deliver(
        &b,
        &a,
        &rx_a,
        udp6(B, A, "fe80::2", "fe80::1", b"link-local"),
    );
    assert_eq!(hub.take_error(), None);
}

pub fn invalid_bridge_never_falls_back_to_nat() {
    assert!(
        HostNetBackend::start(HostNetConfig {
            guest_mac: A,
            mode: NetMode::Bridge {
                interface: String::new()
            },
            ..Default::default()
        })
        .is_err()
    );
}
