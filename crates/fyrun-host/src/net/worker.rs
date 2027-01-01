use super::config::valid_mac;
use super::queue::MAX_FRAME;
use super::tcp::Tcp;
use super::udp::Udp;
use super::{ForwardListener, PreparedNetStack};
use fyrun_types::VmmError;
use smoltcp::time::Instant as SmolInstant;
use smoltcp::wire::EthernetFrame;
use std::net::SocketAddrV4;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

pub(super) const BATCH: usize = 64;
pub(super) trait Link {
    /// None ends the loop. A live batch can carry a MAC update even with no traffic.
    fn next(&mut self, wait: Duration, frames: &mut Vec<Vec<u8>>) -> Option<Option<[u8; 6]>>;
    fn emit(&mut self, frame: Vec<u8>);
    fn error(&mut self, error: VmmError);
}

struct Legacy<F> {
    tx: Receiver<Vec<u8>>,
    send_rx: F,
    stop: Arc<AtomicBool>,
}

impl<F: FnMut(Vec<u8>)> Link for Legacy<F> {
    fn next(&mut self, wait: Duration, frames: &mut Vec<Vec<u8>>) -> Option<Option<[u8; 6]>> {
        if self.stop.load(Ordering::Acquire) {
            return None;
        }
        match self.tx.recv_timeout(wait.min(Duration::from_millis(5))) {
            Ok(frame) => {
                frames.push(frame);
                frames.extend(self.tx.try_iter().take(BATCH - 1));
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return None,
        }
        Some(None)
    }

    fn emit(&mut self, frame: Vec<u8>) {
        (self.send_rx)(frame);
    }
    fn error(&mut self, error: VmmError) {
        eprintln!("host network: {error}");
    }
}

impl PreparedNetStack {
    /// Legacy synchronous entry point. Channel disconnect or the stop flag ends the loop.
    pub fn run_worker<F: FnMut(Vec<u8>)>(
        self,
        tx_rx: Receiver<Vec<u8>>,
        send_rx: F,
        stop: Arc<AtomicBool>,
    ) {
        let mut link = Legacy {
            tx: tx_rx,
            send_rx,
            stop,
        };
        let result = Worker::new(self, &mut link).and_then(|mut worker| {
            worker.run(&mut link);
            worker.shutdown()
        });
        if let Err(e) = result {
            link.error(e);
        }
    }
}

pub(super) struct Worker {
    pub guest_ip: std::net::Ipv4Addr,
    pub tcp: Tcp,
    pub udp: Udp,
    pub dns: SocketAddrV4,
    listeners: Vec<ForwardListener>,
    mac: [u8; 6],
    private_peer: Option<[u8; 6]>,
}

impl Worker {
    pub fn new(stack: PreparedNetStack, link: &mut dyn Link) -> Result<Self, VmmError> {
        Ok(Self {
            guest_ip: stack.guest_ip,
            tcp: Tcp::new(link)?,
            udp: Udp::new(),
            dns: stack.host_dns,
            listeners: stack.listeners,
            mac: stack.guest_mac,
            private_peer: None,
        })
    }

    fn reply_mac(&self) -> [u8; 6] {
        self.private_peer.unwrap_or(self.mac)
    }

    fn refresh_tcp_peer(&mut self, time: SmolInstant, link: &mut dyn Link) {
        self.tcp.learn(self.guest_ip, self.reply_mac(), time, link);
    }

    // A private VirtIO link can send from zero during guest initialization.
    // Use the same peer for TCP and UDP without changing the configured
    // address or allowing an arbitrary source to redirect a private link.
    pub(super) fn observe_peer(&mut self, src: [u8; 6], time: SmolInstant, link: &mut dyn Link) {
        if let Some(peer) = self.private_peer
            && (src == [0; 6] || src == self.mac)
            && src != peer
        {
            self.private_peer = Some(src);
            self.refresh_tcp_peer(time, link);
        }
    }

    pub fn run(&mut self, link: &mut dyn Link) {
        let start = Instant::now();
        let mut frames = Vec::with_capacity(BATCH);
        let mut refresh = start;
        loop {
            let wait = if self.tcp.active() || self.udp.active() {
                1
            } else if self.listeners.is_empty() {
                // No host socket needs polling. Sleep until TX, control or neighbor refresh.
                30_000
            } else {
                5
            };
            let Some(update) = link.next(Duration::from_millis(wait), &mut frames) else {
                break;
            };
            let now = Instant::now();
            let time = SmolInstant::from_millis(now.duration_since(start).as_millis() as i64);
            if let Some(mac) = update {
                self.private_peer = Some(mac);
                self.mac = mac;
                refresh = now;
            }
            if now >= refresh {
                self.refresh_tcp_peer(time, link);
                refresh = now + Duration::from_secs(30);
            }
            for frame in frames.drain(..) {
                if frame.len() > MAX_FRAME {
                    continue;
                }
                if self.private_peer.is_none()
                    && let Ok(eth) = EthernetFrame::new_checked(&frame)
                {
                    let src = eth.src_addr().0;
                    if valid_mac(src) && self.mac != src {
                        self.mac = src;
                        self.tcp.learn(self.guest_ip, src, time, link);
                    }
                }
                self.process(frame, now, time, link);
            }
            self.tcp.poll(&self.listeners, time, link);
            self.udp.poll(now, self.reply_mac(), link);
        }
    }

    pub fn shutdown(&mut self) -> Result<(), VmmError> {
        self.tcp.shutdown()
    }
}
