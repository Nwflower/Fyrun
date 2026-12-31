use super::config::valid_mac;
use super::worker::BATCH;
use super::{HostNet, NetSend, discover_host_dns};
use crate::{IpcAddress, IpcListener, IpcStream};
use std::collections::HashMap;
use std::net::SocketAddrV4;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{Builder, JoinHandle};
use std::time::{Duration, Instant};
use vmm_contracts::VmmError;

mod wire;
pub use wire::SwitchPort;

const MAX_PORTS: usize = 16;
const MAX_MACS: usize = 256;
const AGE: Duration = Duration::from_secs(300);
const IDLE: Duration = Duration::from_millis(1);

pub(super) fn validate(address: &IpcAddress) -> Result<(), VmmError> {
    #[cfg(windows)]
    if let IpcAddress::NamedPipe(path) = address
        && let Some(name) = path.strip_prefix(r"\\.\pipe\")
        && !name.is_empty()
        && !name.contains(['\\', '/', '\0'])
        && path.encode_utf16().count() <= 256
    {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    if let IpcAddress::UnixSocket(path) = address
        && (1..108).contains(&path.as_os_str().len())
        && !path.as_os_str().as_encoded_bytes().contains(&0)
    {
        return Ok(());
    }
    Err(VmmError::InvalidConfig(
        "invalid local switch endpoint".into(),
    ))
}

#[derive(Default)]
struct Status {
    stop: AtomicBool,
    ports: AtomicUsize,
    dropped: AtomicU64,
    error: Mutex<Option<VmmError>>,
}

impl Status {
    fn report(&self, err: VmmError) {
        self.error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert(err);
    }
}

/// One owner per IPC address. Each VM connects with its own SwitchPort.
pub struct VirtualSwitchHub {
    status: Arc<Status>,
    thread: Mutex<Option<JoinHandle<Result<(), VmmError>>>>,
}

impl VirtualSwitchHub {
    pub fn bind(address: &IpcAddress, uplink_nat: bool) -> Result<Self, VmmError> {
        Self::start(address, uplink_nat.then(discover_host_dns))
    }

    /// Enable NAT with an explicit host DNS endpoint (including a private resolver).
    pub fn bind_with_dns(address: &IpcAddress, dns: SocketAddrV4) -> Result<Self, VmmError> {
        if dns.port() == 0
            || dns.ip().is_unspecified()
            || dns.ip().is_multicast()
            || dns.ip().is_broadcast()
        {
            return Err(VmmError::InvalidConfig(
                "invalid upstream DNS endpoint".into(),
            ));
        }
        Self::start(address, Some(dns))
    }

    fn start(address: &IpcAddress, dns: Option<SocketAddrV4>) -> Result<Self, VmmError> {
        validate(address)?;
        let listener = IpcListener::bind(address)?;
        let status = Arc::new(Status::default());
        let mut core = Core {
            ports: std::array::from_fn(|_| None),
            table: Table::default(),
            status: status.clone(),
            dns,
        };
        let thread = Builder::new()
            .name("reims-switch".into())
            .spawn(move || {
                let result = core.run(listener);
                if let Err(err) = &result {
                    core.status.report(err.clone());
                }
                result
            })
            .map_err(|e| VmmError::Device(format!("spawn switch: {e}")))?;
        Ok(Self {
            status,
            thread: Mutex::new(Some(thread)),
        })
    }

    pub fn port_count(&self) -> usize {
        self.status.ports.load(Ordering::Acquire)
    }

    pub fn dropped_frames(&self) -> u64 {
        self.status.dropped.load(Ordering::Relaxed)
    }

    pub fn take_error(&self) -> Option<VmmError> {
        self.status
            .error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    pub fn shutdown(&self) -> Result<(), VmmError> {
        let mut slot = self.thread.lock().unwrap_or_else(|e| e.into_inner());
        self.status.stop.store(true, Ordering::Release);
        if let Some(thread) = slot.take() {
            thread
                .join()
                .map_err(|_| VmmError::Device("switch worker panicked".into()))??;
        }
        Ok(())
    }
}

impl Drop for VirtualSwitchHub {
    fn drop(&mut self) {
        if let Err(e) = self.shutdown() {
            eprintln!("switch cleanup: {e}");
        }
    }
}

#[derive(Default)]
struct Table(HashMap<[u8; 6], (usize, Instant)>);

impl Table {
    fn route(&mut self, frame: &[u8], port: usize, now: Instant) -> Option<usize> {
        // The wire decoder guarantees the complete Ethernet header.
        let mut src = [0; 6];
        src.copy_from_slice(&frame[6..12]);
        if valid_mac(src) {
            if self.0.len() >= MAX_MACS
                && !self.0.contains_key(&src)
                && let Some((&oldest, _)) = self.0.iter().min_by_key(|(_, (_, seen))| *seen)
            {
                self.0.remove(&oldest);
            }
            self.0.insert(src, (port, now));
        }
        self.0
            .get(&frame[..6])
            .and_then(|&(dest, seen)| (now.duration_since(seen) < AGE).then_some(dest))
    }
}

struct Core {
    ports: [Option<HostNet>; MAX_PORTS],
    table: Table,
    status: Arc<Status>,
    dns: Option<SocketAddrV4>,
}

impl Core {
    fn attach(&mut self, stream: IpcStream) -> Result<(), VmmError> {
        let index = self
            .ports
            .iter()
            .position(Option::is_none)
            .ok_or_else(|| VmmError::Device("switch port limit reached".into()))?;
        let port = wire::accept(stream, index, self.dns, self.status.clone())?;
        self.ports[index] = Some(port);
        self.status.ports.fetch_add(1, Ordering::Release);
        Ok(())
    }

    fn detach(&mut self, index: usize) {
        if let Some(port) = self.ports[index].take() {
            self.table.0.retain(|_, (id, _)| *id != index);
            if let Err(e) = port.shutdown() {
                self.status.report(e);
            }
            // Publish removal only after the worker's final status is visible.
            self.status.ports.fetch_sub(1, Ordering::Release);
        }
    }

    fn forward(&mut self, index: usize, frame: &[u8]) {
        let dest = self.table.route(frame, index, Instant::now());
        if self.dns.is_some() && frame[..6] == super::GATEWAY_MAC {
            return;
        }
        for (id, port) in self.ports.iter().enumerate() {
            if id == index || dest.is_some_and(|target| target != id) {
                continue;
            }
            if let Some(port) = port {
                match port.send_frame(frame) {
                    Ok(NetSend::Sent) => {}
                    Ok(NetSend::WouldBlock) => {
                        self.status.dropped.fetch_add(1, Ordering::Relaxed);
                    }
                    // A stopped worker may still occupy its slot until the
                    // next receive pass. detach reports its actual exit result.
                    Err(VmmError::VmState(_)) => {}
                    Err(e) => self.status.report(e),
                }
            }
        }
    }

    fn run(&mut self, listener: IpcListener) -> Result<(), VmmError> {
        let mut wait = IDLE;
        let mut next_probe = Instant::now();
        let mut sweep = Instant::now() + AGE;
        while !self.status.stop.load(Ordering::Acquire) {
            // During bursts avoid creating and cancelling a pipe accept for
            // every batch. An idle pass still sleeps in the listener.
            if !wait.is_zero() || Instant::now() >= next_probe {
                if let Some(stream) = listener.accept_timeout(wait)?
                    && let Err(e) = self.attach(stream)
                {
                    self.status.report(e);
                }
                next_probe = Instant::now() + IDLE;
            }
            wait = IDLE;
            if Instant::now() >= sweep {
                self.table.0.retain(|_, (_, seen)| seen.elapsed() < AGE);
                sweep = Instant::now() + AGE;
            }
            for index in 0..MAX_PORTS {
                for _ in 0..BATCH {
                    let Some(port) = &self.ports[index] else {
                        break;
                    };
                    match port.receive_frame() {
                        Ok(Some(frame)) => {
                            self.forward(index, &frame);
                            wait = Duration::ZERO;
                        }
                        Ok(None) => break,
                        Err(VmmError::VmState(_)) => {
                            self.detach(index);
                            break;
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
        }
        Ok(())
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        for port in self.ports.iter().flatten() {
            port.request_stop();
        }
        for index in 0..MAX_PORTS {
            self.detach(index);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stopped_destination_leaves_error_reporting_to_detach() {
        for result in [Ok(()), Err(VmmError::Device("bad frame".into()))] {
            let mut core = Core {
                ports: std::array::from_fn(|_| None),
                table: Table::default(),
                status: Arc::new(Status::default()),
                dns: None,
            };
            let expected = result.clone().err();
            let port = HostNet::ethernet("switch-test", move |_| result).unwrap();
            let start = Instant::now();
            while port.link_up() {
                assert!(start.elapsed() < Duration::from_secs(5));
                std::thread::yield_now();
            }
            core.ports[1] = Some(port);
            core.status.ports.store(1, Ordering::Release);
            core.forward(0, &[0xff; 14]);
            core.detach(1);
            assert_eq!(*core.status.error.lock().unwrap(), expected);
        }
    }

    #[test]
    fn bounds_moves_and_expires_mac_entries() {
        let mut table = Table::default();
        let mut frame = [0; 14];
        let now = Instant::now();
        for i in 0..=MAX_MACS {
            frame[6] = 2;
            frame[10..12].copy_from_slice(&(i as u16).to_be_bytes());
            table.route(&frame, 0, now + Duration::from_millis(i as u64));
        }
        assert_eq!(table.0.len(), MAX_MACS);
        assert!(!table.0.contains_key(&[2, 0, 0, 0, 0, 0]));
        frame.copy_within(6..12, 0);
        let later = now + Duration::from_secs(1);
        assert_eq!(table.route(&frame, 2, later), Some(2));
        frame[6] = 1;
        assert_eq!(table.route(&frame, 0, later + AGE), None);
        assert_eq!(table.0.len(), MAX_MACS);
    }
}
