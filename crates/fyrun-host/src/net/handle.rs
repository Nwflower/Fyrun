use super::queue::Queues;
use super::worker::{Link, Worker};
use super::{
    BoundPortForward, HostNetConfig, NetConfig, NetMode, NetSend, NetStats, PreparedNetStack,
    SwitchPort,
};
use fyrun_types::VmmError;
use std::sync::{Arc, Mutex};
use std::thread::{Builder, JoinHandle};

/// Clones share one link. The last handle stops and joins the worker.
#[derive(Clone)]
pub struct HostNet(Arc<Inner>);

struct Inner {
    ethernet: bool,
    forwards: Vec<BoundPortForward>,
    queues: Arc<Queues>,
    thread: Mutex<Option<JoinHandle<Result<(), VmmError>>>>,
}

// The worker never owns Inner, so the last handle can always join it.
struct OnExit(Arc<Queues>);
impl Drop for OnExit {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0
                .error(VmmError::Device("network worker panicked".into()));
        }
        self.0.stop();
    }
}

impl PreparedNetStack {
    pub fn spawn(self) -> Result<HostNet, VmmError> {
        let forwards = self.bound_forwards.clone();
        let mut queues = Arc::new(Queues::default());
        let mut worker = Worker::new(self, &mut queues)?;
        HostNet::spawn("reims-host-net", queues, Some(forwards), move |link| {
            worker.run(link);
            worker.shutdown()
        })
    }
}

impl HostNet {
    pub fn bind(config: impl Into<HostNetConfig>) -> Result<Self, VmmError> {
        let config = config.into();
        config.validate()?;
        match config.mode {
            NetMode::Nat => PreparedNetStack::bind(&NetConfig {
                guest_mac: config.guest_mac,
                port_forwards: config.port_forwards,
            })
            .map_err(VmmError::InvalidConfig)?
            .spawn(),
            NetMode::Switch {
                address,
                uplink_nat,
            } => Ok(SwitchPort::connect(&address, uplink_nat)?.into_host_net()),
            NetMode::Bridge { interface } => super::bridge::open(&interface),
        }
    }

    pub(super) fn ethernet(
        name: &'static str,
        run: impl FnOnce(&mut Arc<Queues>) -> Result<(), VmmError> + Send + 'static,
    ) -> Result<Self, VmmError> {
        Self::spawn(name, Arc::new(Queues::default()), None, run)
    }

    fn spawn(
        name: &'static str,
        queues: Arc<Queues>,
        nat_forwards: Option<Vec<BoundPortForward>>,
        run: impl FnOnce(&mut Arc<Queues>) -> Result<(), VmmError> + Send + 'static,
    ) -> Result<Self, VmmError> {
        let mut exit = OnExit(queues.clone());
        let thread = Builder::new()
            .name(name.into())
            .spawn(move || {
                let result = run(&mut exit.0);
                if let Err(err) = &result {
                    exit.0.error(err.clone());
                }
                result
            })
            .map_err(|e| VmmError::Device(format!("spawn {name}: {e}")))?;
        Ok(Self(Arc::new(Inner {
            ethernet: nat_forwards.is_none(),
            forwards: nat_forwards.unwrap_or_default(),
            queues,
            thread: Mutex::new(Some(thread)),
        })))
    }

    pub(super) fn request_stop(&self) {
        self.0.queues.stop();
    }

    pub fn bound_forwards(&self) -> &[BoundPortForward] {
        &self.0.forwards
    }

    /// Copies a frame into the guest TX queue without waiting for space.
    pub fn send_frame(&self, frame: &[u8]) -> Result<NetSend, VmmError> {
        if self.0.ethernet && frame.len() < 14 {
            return Err(VmmError::InvalidConfig("short Ethernet frame".into()));
        }
        self.0.queues.send(frame)
    }

    pub fn receive_frame(&self) -> Result<Option<Vec<u8>>, VmmError> {
        self.0.queues.receive()
    }

    pub fn link_up(&self) -> bool {
        self.0.queues.link_up()
    }

    pub fn set_mac(&self, mac: [u8; 6]) -> Result<(), VmmError> {
        self.0.queues.set_mac(mac)
    }

    pub fn stats(&self) -> NetStats {
        self.0.queues.stats()
    }

    /// Takes the first unreported asynchronous error. The error count is cumulative.
    pub fn take_error(&self) -> Option<VmmError> {
        self.0.queues.take_error()
    }

    /// Stops all clones, discards queued frames and joins all network threads.
    pub fn shutdown(&self) -> Result<(), VmmError> {
        self.0.shutdown()
    }
}

impl Inner {
    fn shutdown(&self) -> Result<(), VmmError> {
        // Serialize concurrent shutdown calls until join has actually completed.
        let mut slot = self.thread.lock().unwrap_or_else(|e| e.into_inner());
        self.queues.stop();
        if let Some(thread) = slot.take() {
            thread
                .join()
                .map_err(|_| VmmError::Device("network worker panicked".into()))??;
        }
        Ok(())
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Err(e) = self.shutdown() {
            eprintln!("host network cleanup: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_dns_replies_track_validated_peer_without_reconfiguring_mac() {
        use crate::net::{DNS_IP, GATEWAY_MAC, GUEST_IP, build_udp_ipv4_frame};
        use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
        use std::time::{Duration, Instant};

        let timeout = Duration::from_secs(4);
        let dns = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        dns.set_read_timeout(Some(timeout)).unwrap();
        let mut stack = PreparedNetStack::bind(&NetConfig::default()).unwrap();
        stack.host_dns = SocketAddrV4::new(Ipv4Addr::LOCALHOST, dns.local_addr().unwrap().port());
        let mac = stack.guest_mac;
        let net = stack.spawn().unwrap();
        net.set_mac(mac).unwrap();
        for (src, dst) in [([0; 6], [0; 6]), (mac, mac), ([2; 6], mac)] {
            let query =
                build_udp_ipv4_frame(src, GATEWAY_MAC, GUEST_IP, 51515, DNS_IP, 53, b"query");
            net.send_frame(&query).unwrap();
            let mut data = [0; 32];
            let (n, peer) = dns.recv_from(&mut data).unwrap();
            assert_eq!(&data[..n], b"query");
            dns.send_to(b"answer", peer).unwrap();
            let deadline = Instant::now() + timeout;
            let reply = loop {
                if let Some(frame) = net.receive_frame().unwrap() {
                    break frame;
                }
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(1));
            };
            assert_eq!(
                reply,
                build_udp_ipv4_frame(GATEWAY_MAC, dst, DNS_IP, 53, GUEST_IP, 51515, b"answer")
            );
        }
        net.shutdown().unwrap();
    }

    #[test]
    fn no_worker_retains_queues_after_join() {
        for explicit in [false, true] {
            let net = HostNet::bind(&NetConfig::default()).unwrap();
            let queues = Arc::downgrade(&net.0.queues);
            assert_eq!(queues.strong_count(), 2);
            if explicit {
                net.shutdown().unwrap();
                assert_eq!(queues.strong_count(), 1);
            }
            drop(net);
            assert_eq!(queues.strong_count(), 0);
        }
    }
}
