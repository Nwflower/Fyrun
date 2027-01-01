use super::dial::DialPool;
use super::phy::VirtualPhy;
use super::process::Flow;
use super::worker::Link;
use super::{DNS_IP, ForwardListener, GATEWAY_IP, GATEWAY_MAC, GUEST_IP};
use fyrun_types::VmmError;
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::socket::tcp::{Socket, SocketBuffer, State};
use smoltcp::time::{Duration, Instant};
use smoltcp::wire::{
    ArpOperation, ArpPacket, ArpRepr, EthernetAddress, EthernetFrame, EthernetProtocol,
    EthernetRepr, HardwareAddress, IpCidr,
};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddrV4, TcpStream};

pub(super) const MAX_TCP: usize = 128;

pub(super) struct Tcp {
    iface: Interface,
    sockets: SocketSet<'static>,
    dials: DialPool,
    pending: HashMap<Flow, Option<Vec<u8>>>,
    active: HashMap<Flow, Connection>,
    ephemeral: u16,
}

struct Connection {
    handle: SocketHandle,
    stream: TcpStream,
    write_closed: bool,
}

impl Tcp {
    pub fn new(link: &mut dyn Link) -> Result<Self, VmmError> {
        let mut cfg = Config::new(HardwareAddress::Ethernet(EthernetAddress(GATEWAY_MAC)));
        cfg.random_seed = 0x5245_494D_5356_4D4D ^ u64::from(std::process::id());
        let mut iface = Interface::new(cfg, &mut VirtualPhy { frame: None, link }, Instant::ZERO);
        iface.set_any_ip(true);
        iface.update_ip_addrs(|addrs| {
            for ip in [GATEWAY_IP, DNS_IP] {
                if addrs.push(IpCidr::new(ip.into(), 24)).is_err() {
                    break;
                }
            }
        });
        if iface.ip_addrs().len() != 2 {
            return Err(VmmError::Device(
                "insufficient interface address capacity".into(),
            ));
        }
        Ok(Self {
            iface,
            sockets: SocketSet::new(Vec::new()),
            dials: DialPool::new()?,
            pending: HashMap::new(),
            active: HashMap::new(),
            ephemeral: 49152,
        })
    }

    pub fn active(&self) -> bool {
        !self.active.is_empty() || !self.pending.is_empty()
    }
    fn full(&self) -> bool {
        self.active.len() + self.pending.len() >= MAX_TCP
    }

    pub fn shutdown(&mut self) -> Result<(), VmmError> {
        self.dials.shutdown()
    }

    /// Seed the single guest's neighbor entry even before its first ARP request.
    /// The synthetic reply is consumed locally by the interface.
    pub fn learn(
        &mut self,
        ip: std::net::Ipv4Addr,
        mac: [u8; 6],
        now: Instant,
        link: &mut dyn Link,
    ) {
        let eth = EthernetRepr {
            src_addr: EthernetAddress(mac),
            dst_addr: EthernetAddress(GATEWAY_MAC),
            ethertype: EthernetProtocol::Arp,
        };
        let reply = ArpRepr::EthernetIpv4 {
            operation: ArpOperation::Reply,
            source_hardware_addr: eth.src_addr,
            source_protocol_addr: ip,
            target_hardware_addr: eth.dst_addr,
            target_protocol_addr: GATEWAY_IP,
        };
        let mut data = vec![0; eth.buffer_len() + reply.buffer_len()];
        let mut frame = EthernetFrame::new_unchecked(&mut data);
        eth.emit(&mut frame);
        reply.emit(&mut ArpPacket::new_unchecked(frame.payload_mut()));
        self.ingress(data, now, link);
    }

    fn ingress(&mut self, frame: Vec<u8>, now: Instant, link: &mut dyn Link) {
        let mut phy = VirtualPhy {
            frame: Some(frame),
            link,
        };
        self.iface
            .poll_ingress_single(now, &mut phy, &mut self.sockets);
    }

    pub fn cancel_pending(&mut self, key: Flow) -> bool {
        // Keep the slot reserved until its matching dial result is consumed.
        if let Some(syn) = self.pending.get_mut(&key) {
            *syn = None;
            return true;
        }
        false
    }

    pub fn segment(&mut self, key: Flow, frame: Vec<u8>, now: Instant, link: &mut dyn Link) {
        self.ingress(frame, now, link);
        // A reset during SynReceived can restore Listen. Such a socket belongs
        // to one host stream and must never accept another guest tuple.
        if let Some(conn) = self.active.get(&key)
            && self.sockets.get::<Socket>(conn.handle).state() == State::Listen
        {
            self.sockets.remove(conn.handle);
            self.active.remove(&key);
        }
    }

    pub fn syn(
        &mut self,
        key: Flow,
        target: SocketAddrV4,
        frame: Vec<u8>,
        now: Instant,
        link: &mut dyn Link,
    ) {
        if self.pending.contains_key(&key) {
            return;
        }
        if !self.full() && !self.active.contains_key(&key) {
            match self.dials.submit(key, target) {
                Ok(()) => {
                    self.pending.insert(key, Some(frame));
                    return;
                }
                Err(e) => link.error(e),
            }
        }
        // A duplicate reaches its old socket, an unserved SYN receives a reset.
        self.ingress(frame, now, link);
    }

    fn attach(&mut self, key: Flow, stream: TcpStream, outbound: bool) -> io::Result<()> {
        stream.set_nonblocking(true)?;
        stream.set_nodelay(true)?;
        let buffer = || SocketBuffer::new(vec![0; 65_536]);
        let mut socket = Socket::new(buffer(), buffer());
        socket.set_timeout(Some(Duration::from_secs(30)));
        let local = (key.remote_ip, key.remote_port);
        if outbound {
            socket.listen(local).map_err(io::Error::other)?;
        } else {
            socket
                .connect(self.iface.context(), (key.guest_ip, key.guest_port), local)
                .map_err(io::Error::other)?;
        }
        let handle = self.sockets.add(socket);
        self.active.insert(
            key,
            Connection {
                handle,
                stream,
                write_closed: false,
            },
        );
        Ok(())
    }

    fn complete(&mut self, now: Instant, link: &mut dyn Link) {
        while let Some((key, result)) = self.dials.completed() {
            let Some(Some(syn)) = self.pending.remove(&key) else {
                continue;
            };
            if let Err(e) = result.and_then(|stream| self.attach(key, stream, true)) {
                key.trace_gateway("dial failed");
                link.error(VmmError::Device(format!("TCP connect {key:?}: {e}")));
            } else {
                key.trace_gateway("dial connected");
            }
            // Bind the listening socket to THIS tuple before another completion for
            // the same destination. Failed dials instead replay with no listener.
            self.segment(key, syn, now, link);
        }
    }

    fn forward(&mut self, listener: &ForwardListener, link: &mut dyn Link) {
        for _ in 0..16 {
            let stream = match listener.listener.accept() {
                Ok((s, _)) => s,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => {
                    link.error(VmmError::Device(format!("accept port forward: {e}")));
                    break;
                }
            };
            if self.full() {
                link.error(VmmError::Device("TCP connection limit reached".into()));
                break;
            }
            let key = loop {
                let key = Flow {
                    guest_ip: GUEST_IP,
                    guest_port: listener.guest_port,
                    remote_ip: GATEWAY_IP,
                    remote_port: self.ephemeral,
                };
                self.ephemeral = if self.ephemeral >= 64999 {
                    49152
                } else {
                    self.ephemeral + 1
                };
                if !self.pending.contains_key(&key) && !self.active.contains_key(&key) {
                    break key;
                }
            };
            if let Err(e) = self.attach(key, stream, false) {
                link.error(VmmError::Device(format!("forward TCP {key:?}: {e}")));
            }
        }
    }

    pub fn poll(&mut self, listeners: &[ForwardListener], now: Instant, link: &mut dyn Link) {
        self.complete(now, link);
        for listener in listeners {
            self.forward(listener, link);
        }
        for (key, conn) in &mut self.active {
            let socket = self.sockets.get_mut::<Socket>(conn.handle);
            if let Err(e) = conn.pump(socket) {
                link.error(VmmError::Device(format!("relay TCP {key:?}: {e}")));
                socket.abort();
            }
        }
        // Emit pending data, FINs and resets before reclaiming sockets.
        self.iface.poll(
            now,
            &mut VirtualPhy { frame: None, link },
            &mut self.sockets,
        );
        self.active.retain(|_, conn| {
            let socket = self.sockets.get::<Socket>(conn.handle);
            if socket.state() == State::Closed
                || (socket.state() == State::TimeWait && !socket.can_recv())
            {
                self.sockets.remove(conn.handle);
                return false;
            }
            true
        });
    }
}

impl Connection {
    fn pump(&mut self, socket: &mut Socket<'_>) -> io::Result<()> {
        if matches!(
            socket.state(),
            State::SynSent | State::SynReceived | State::Closed
        ) {
            return Ok(());
        }
        socket.set_timeout(None);
        // Use smoltcp's own rings for backpressure. Only commit bytes actually
        // accepted by the opposite socket, including partial writes at ring wrap.
        if socket.can_recv() {
            socket
                .recv(|buf| match self.stream.write(buf) {
                    Ok(0) => (0, Err(io::ErrorKind::WriteZero.into())),
                    Ok(n) => (n, Ok(())),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => (0, Ok(())),
                    Err(e) => (0, Err(e)),
                })
                .map_err(io::Error::other)??;
        }
        if !self.write_closed && !socket.may_recv() {
            self.stream.shutdown(Shutdown::Write)?;
            self.write_closed = true;
        }
        if socket.can_send() {
            let eof = socket
                .send(|buf| match self.stream.read(buf) {
                    Ok(n) => (n, Ok(n == 0)),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => (0, Ok(false)),
                    Err(e) => (0, Err(e)),
                })
                .map_err(io::Error::other)??;
            if eof {
                socket.close();
            }
        }
        Ok(())
    }
}
