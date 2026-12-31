use super::{IDLE, Status, validate};
use crate::net::queue::{MAX_FRAME, Queues};
use crate::net::{
    DEFAULT_GUEST_MAC, GATEWAY_IP, GATEWAY_MAC, GUEST_IP, HostNet, NetSend, PreparedNetStack,
};
use crate::{IpcAddress, IpcStream};
use smoltcp::wire::{IpProtocol, Ipv4Packet, UdpPacket};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;
use vmm_contracts::VmmError;

const CONNECT: Duration = Duration::from_secs(3);
const IO_LIMIT: Duration = Duration::from_millis(250);
const MAGIC: &[u8; 4] = b"RVS1";

pub struct SwitchPort {
    net: HostNet,
    guest_ip: Option<Ipv4Addr>,
}

impl SwitchPort {
    pub fn connect(address: &IpcAddress, uplink_nat: bool) -> Result<Self, VmmError> {
        validate(address)?;
        let mut stream = IpcStream::connect(address, CONNECT)?;
        stream.set_read_timeout(Some(CONNECT)).map_err(device)?;
        let mut hello = [0; 5];
        stream.read_exact(&mut hello).map_err(device)?;
        let last = hello[4];
        if &hello[..4] != MAGIC
            || (last != 0) != uplink_nat
            || (uplink_nat
                && !(GUEST_IP.octets()[3]..GUEST_IP.octets()[3] + super::MAX_PORTS as u8)
                    .contains(&last))
        {
            return Err(VmmError::InvalidConfig(
                "switch protocol or uplink mismatch".into(),
            ));
        }
        let guest_ip = uplink_nat.then(|| Ipv4Addr::new(10, 0, 2, last));
        let net = start(stream, None)?;
        Ok(Self { net, guest_ip })
    }

    pub fn guest_ip(&self) -> Option<Ipv4Addr> {
        self.guest_ip
    }

    pub fn into_host_net(self) -> HostNet {
        self.net
    }
}

impl std::ops::Deref for SwitchPort {
    type Target = HostNet;
    fn deref(&self) -> &Self::Target {
        &self.net
    }
}

struct Server {
    status: Arc<Status>,
    nat: Option<(Ipv4Addr, HostNet)>,
}

pub(super) fn accept(
    stream: IpcStream,
    index: usize,
    dns: Option<SocketAddrV4>,
    status: Arc<Status>,
) -> Result<HostNet, VmmError> {
    let nat = if let Some(host_dns) = dns {
        let guest_ip = Ipv4Addr::new(10, 0, 2, GUEST_IP.octets()[3] + index as u8);
        let net = PreparedNetStack {
            guest_mac: DEFAULT_GUEST_MAC,
            guest_ip,
            listeners: Vec::new(),
            bound_forwards: Vec::new(),
            host_dns,
        }
        .spawn()?;
        Some((guest_ip, net))
    } else {
        None
    };
    start(stream, Some(Server { status, nat }))
}

fn device(err: io::Error) -> VmmError {
    VmmError::Device(format!("switch IPC: {err}"))
}

fn start(mut stream: IpcStream, server: Option<Server>) -> Result<HostNet, VmmError> {
    stream.set_read_timeout(Some(IO_LIMIT)).map_err(device)?;
    stream.set_write_timeout(Some(IO_LIMIT)).map_err(device)?;
    HostNet::ethernet("reims-switch-port", move |q| {
        if let Some(peer) = &server {
            let mut hello = [0; 5];
            hello[..4].copy_from_slice(MAGIC);
            hello[4] = peer.nat.as_ref().map_or(0, |(ip, _)| ip.octets()[3]);
            stream.write_all(&hello).map_err(device)?;
        }
        let mut rx = ReceiveBuffer {
            bytes: [0; 16 * 1024],
            used: 0,
        };
        match run(&mut stream, server.as_ref(), q, &mut rx) {
            // A client closing with unread broadcasts can reset its socket
            // or break a concurrent pipe write. Only a complete inbound
            // record boundary makes this equivalent to a clean server EOF.
            Err(e)
                if server.is_some()
                    && rx.used == 0
                    && matches!(
                        e.kind(),
                        io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe
                    ) =>
            {
                Ok(())
            }
            result => result.map_err(device),
        }
    })
}

// Only frames to the virtual router and broadcast DHCP/ARP enter NAT.
// DHCP and ARP broadcasts also traverse the fabric. No multicast is proxied.
fn ingress(server: Option<&Server>, q: &mut Arc<Queues>, frame: &[u8]) -> io::Result<()> {
    if let Some(peer) = server
        && let Some((lease, nat)) = &peer.nat
    {
        let gateway = frame[..6] == GATEWAY_MAC;
        let broadcast = frame[..6] == [0xff; 6];
        let to_nat = match &frame[12..14] {
            [8, 6] => gateway || broadcast,
            [8, 0] if gateway || broadcast => {
                Ipv4Packet::new_checked(&frame[14..]).is_ok_and(|ip| {
                    let dhcp = (ip.dst_addr().is_broadcast() || ip.dst_addr() == GATEWAY_IP)
                        && ip.next_header() == IpProtocol::Udp
                        && UdpPacket::new_checked(ip.payload())
                            .is_ok_and(|udp| udp.src_port() == 68 && udp.dst_port() == 67);
                    dhcp || (gateway && ip.src_addr() == *lease)
                })
            }
            _ => false,
        };
        if to_nat && nat.send_frame(frame).map_err(io::Error::other)? == NetSend::WouldBlock {
            peer.status
                .dropped
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
    // The hub must also learn a source that only talks to the gateway.
    if !q.push_rx(frame.to_vec())
        && let Some(peer) = server
    {
        peer.status
            .dropped
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    Ok(())
}

fn send(stream: &mut IpcStream, frame: &[u8]) -> io::Result<()> {
    let mut record = [0; MAX_FRAME + 2];
    record[..2].copy_from_slice(&(frame.len() as u16).to_be_bytes());
    record[2..frame.len() + 2].copy_from_slice(frame);
    stream.write_all(&record[..frame.len() + 2])
}

struct ReceiveBuffer {
    bytes: [u8; 16 * 1024],
    used: usize,
}

fn run(
    stream: &mut IpcStream,
    server: Option<&Server>,
    q: &mut Arc<Queues>,
    rx: &mut ReceiveBuffer,
) -> io::Result<()> {
    let buf = &mut rx.bytes;
    let mut batch = Vec::new();
    let mut wait = Duration::ZERO;
    // At most four fabric and four NAT writes between read turns. This
    // leaves room for both directions in the 64 KiB pipe buffers.
    while q.take_batch(wait, &mut batch, 4).is_some() {
        wait = IDLE;
        for _ in 0..8 {
            if stream.idle()? {
                break;
            }
            let n = stream.read(&mut buf[rx.used..])?;
            if n == 0 {
                if rx.used != 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "partial switch record",
                    ));
                }
                return Ok(());
            }
            rx.used += n;
            let mut pos = 0;
            while rx.used - pos >= 2 {
                let len = usize::from(u16::from_be_bytes([buf[pos], buf[pos + 1]]));
                if !(14..=MAX_FRAME).contains(&len) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid Ethernet length",
                    ));
                }
                let end = pos + 2 + len;
                if end > rx.used {
                    break;
                }
                ingress(server, q, &buf[pos + 2..end])?;
                pos = end;
            }
            buf.copy_within(pos..rx.used, 0);
            rx.used -= pos;
            wait = Duration::ZERO;
        }
        if let Some(peer) = server
            && let Some((_, nat)) = &peer.nat
        {
            if let Some(err) = nat.take_error() {
                peer.status.report(err);
            }
            for _ in 0..4 {
                let Some(frame) = nat.receive_frame().map_err(io::Error::other)? else {
                    break;
                };
                send(stream, &frame)?;
                wait = Duration::ZERO;
            }
        }
        for frame in batch.drain(..) {
            if !q.link_up() {
                return Ok(());
            }
            send(stream, &frame)?;
            wait = Duration::ZERO;
        }
    }
    Ok(())
}
