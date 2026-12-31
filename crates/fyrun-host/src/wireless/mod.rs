//! Host-local BLE and AWDL switch. Only worker threads touch IPC after connect.
mod hub;
mod protocol;
mod switch;

use crate::{IpcAddress, IpcStream};
use fyrun_types::VmmError;
pub use hub::WirelessBusHub;
pub use protocol::{
    Address, Advertising, Announcement, MAX_ACL, Queue, RSSI, Reception, Transmission,
};
use protocol::{Reply, Request, read, send};
use std::{
    collections::VecDeque,
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread::{self, JoinHandle},
    time::Duration,
};

pub const CAPACITY: usize = 64;
type Result<T> = std::result::Result<T, VmmError>;
pub type Wake = Arc<dyn Fn(Queue) + Send + Sync>;

fn error(e: impl ToString) -> VmmError {
    VmmError::Device(format!("wireless IPC: {}", e.to_string()))
}
fn lock<T>(m: &Mutex<T>) -> Result<MutexGuard<'_, T>> {
    m.lock().map_err(|_| error("poisoned lock"))
}
fn configure(stream: &IpcStream) -> Result<()> {
    let timeout = Some(Duration::from_secs(2));
    stream.set_write_timeout(timeout).map_err(error)?;
    stream.set_read_timeout(timeout).map_err(error)
}

#[derive(Default, Clone, Copy, Debug)]
pub struct Stats {
    pub rx_dropped: u64,
    pub hub_dropped: u64,
    pub tx_full: u64,
    pub pending: usize,
    pub connected_acl: bool,
}
#[derive(Default)]
struct Port {
    tx: VecDeque<Transmission>,
    staged: Option<Vec<Transmission>>,
    reset_bt: usize,
    reset_awdl: usize,
    rx: [VecDeque<Reception>; 3],
    wake: Option<Wake>,
    stats: Stats,
    failure: Option<VmmError>,
    stop: bool,
}
impl Port {
    fn enqueue(&mut self, tx: Vec<Transmission>) {
        for packet in &tx {
            match packet {
                Transmission::Reset => {
                    self.reset_bt += 1;
                    self.rx[Queue::Bluetooth as usize].clear();
                }
                Transmission::Subscribe(false) => {
                    self.reset_awdl += 1;
                    self.rx[Queue::Management as usize].clear();
                    self.rx[Queue::Data as usize].clear();
                }
                _ => {}
            }
        }
        self.stats.pending += tx.len();
        self.tx.extend(tx);
    }
    fn active(&self) -> Result<()> {
        if let Some(e) = &self.failure {
            return Err(e.clone());
        }
        if self.stop {
            return Err(error("closed peer"));
        }
        Ok(())
    }
}
#[derive(Default)]
struct Shared {
    port: Mutex<Port>,
    drained: Condvar,
}
impl Shared {
    fn run(&self, mut stream: IpcStream) -> Result<()> {
        loop {
            let (stop, tx) = {
                let mut port = lock(&self.port)?;
                (port.stop, port.tx.pop_front())
            };
            if stop {
                send(&mut stream, &Request::Bye).map_err(error)?;
                read::<Reply>(&mut stream).map_err(error)?;
                return Ok(());
            }
            let sent = tx.is_some();
            let bt_reset = matches!(tx, Some(Transmission::Reset));
            let awdl_reset = matches!(tx, Some(Transmission::Subscribe(false)));
            send(&mut stream, &Request::Poll(tx)).map_err(error)?;
            let reply: Reply = read(&mut stream).map_err(error)?;
            let mut port = lock(&self.port)?;
            if sent {
                port.stats.pending -= 1;
                self.drained.notify_all();
            }
            port.stats.hub_dropped = reply.dropped;
            port.stats.connected_acl = reply.connected;
            let idle = reply.packet.is_none() && port.tx.is_empty() && !sent;
            let mut wake = None;
            if let Some(packet) = reply.packet {
                if !packet.valid() {
                    return Err(error("malformed RF reception"));
                }
                let q = packet.queue();
                let resetting = if q == Queue::Bluetooth {
                    port.reset_bt > 0
                } else {
                    port.reset_awdl > 0
                };
                let rx = &mut port.rx[q as usize];
                if !resetting && rx.len() < CAPACITY {
                    rx.push_back(packet);
                    wake = Some(q);
                } else {
                    port.stats.rx_dropped = port.stats.rx_dropped.saturating_add(1);
                }
            }
            port.reset_bt -= usize::from(bt_reset);
            port.reset_awdl -= usize::from(awdl_reset);
            let callback = port.wake.clone();
            drop(port);
            if let Some(cb) = callback {
                if let Some(q) = wake {
                    cb(q);
                }
                // Queue capacity became available for a stalled producer.
                if sent {
                    cb(Queue::Data);
                }
            }
            if idle {
                thread::park_timeout(Duration::from_millis(2));
            }
        }
    }
}

pub struct WirelessBusPeer {
    address: Address,
    shared: Arc<Shared>,
    worker: Mutex<Option<JoinHandle<()>>>,
    io_thread: thread::Thread,
}
impl WirelessBusPeer {
    pub fn connect(address: &IpcAddress, id: Address) -> Result<Self> {
        let mut stream = IpcStream::connect(address, Duration::from_secs(2))?;
        configure(&stream)?;
        send(&mut stream, &Request::HelloV1(id)).map_err(error)?;
        read::<Reply>(&mut stream).map_err(error)?;
        let shared = Arc::new(Shared::default());
        let worker_state = shared.clone();
        let worker = thread::Builder::new()
            .name("rf-peer".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    worker_state.run(stream)
                }))
                .unwrap_or_else(|_| Err(error("RF peer callback panicked")));
                if let Err(e) = result {
                    let mut port = worker_state.port.lock().unwrap_or_else(|p| p.into_inner());
                    port.failure = Some(e);
                    worker_state.drained.notify_all();
                }
            })
            .map_err(error)?;
        Ok(Self {
            address: id,
            shared,
            io_thread: worker.thread().clone(),
            worker: Mutex::new(Some(worker)),
        })
    }
    pub fn address(&self) -> Address {
        self.address
    }
    /// A callback must only signal work. Never wait for a controller or IPC here.
    pub fn set_wake(&self, callback: Option<Wake>) -> Result<()> {
        let mut p = lock(&self.shared.port)?;
        p.active()?;
        p.wake = callback;
        Ok(())
    }
    pub fn try_send(&self, tx: Transmission) -> Result<bool> {
        self.try_batch(vec![tx])
    }
    /// Atomically enqueue a group of control updates, or return false for backpressure.
    pub fn try_batch(&self, tx: Vec<Transmission>) -> Result<bool> {
        if tx.len() > CAPACITY || !tx.iter().all(Transmission::valid) {
            return Err(error("invalid transmission"));
        }
        let mut p = lock(&self.shared.port)?;
        p.active()?;
        if p.stats.pending + tx.len() + p.staged.as_ref().map_or(0, Vec::len) > CAPACITY {
            p.stats.tx_full = p.stats.tx_full.saturating_add(1);
            return Ok(false);
        }
        if let Some(staged) = &mut p.staged {
            staged.extend(tx);
        } else {
            p.enqueue(tx);
            self.io_thread.unpark();
        }
        Ok(true)
    }
    pub fn try_recv(&self, queue: Queue) -> Result<Option<Reception>> {
        let mut p = lock(&self.shared.port)?;
        p.active()?;
        Ok(p.rx[queue as usize].pop_front())
    }
    pub fn stats(&self) -> Result<Stats> {
        let p = lock(&self.shared.port)?;
        p.active()?;
        Ok(p.stats)
    }
    /// Lifecycle barrier only. Wait for the switch to acknowledge all submitted TX.
    pub fn flush(&self, timeout: Duration) -> Result<()> {
        let (p, _timeout) = self
            .shared
            .drained
            .wait_timeout_while(lock(&self.shared.port)?, timeout, |p| {
                p.stats.pending != 0 && p.active().is_ok()
            })
            .map_err(|_| error("poisoned barrier"))?;
        p.active()?;
        if p.stats.pending != 0 {
            return Err(error("RF flush timed out"));
        }
        Ok(())
    }
    /// After the caller has quiesced both radios, hold all new transmissions
    /// until the enclosing restore has committed. Drop discards the candidate.
    pub fn stage(&self) -> Result<Staged<'_>> {
        let mut p = lock(&self.shared.port)?;
        p.active()?;
        if p.stats.pending != 0 || p.staged.is_some() {
            return Err(error("RF peer not drained"));
        }
        p.staged = Some(Vec::new());
        Ok(Staged(self, false))
    }
    pub fn shutdown(&self) -> Result<()> {
        let worker = lock(&self.worker)?.take();
        if let Some(worker) = worker {
            lock(&self.shared.port)?.stop = true;
            worker.thread().unpark();
            if worker.thread().id() != thread::current().id() {
                worker.join().map_err(|_| error("RF worker panicked"))?;
            }
            if let Some(e) = lock(&self.shared.port)?.failure.take() {
                return Err(e);
            }
        }
        Ok(())
    }
}
pub struct Staged<'a>(&'a WirelessBusPeer, bool);
impl Staged<'_> {
    pub fn publish(mut self) -> Result<()> {
        let mut p = lock(&self.0.shared.port)?;
        p.active()?;
        let tx = p
            .staged
            .take()
            .ok_or_else(|| error("missing RF transaction"))?;
        p.enqueue(tx);
        self.1 = true;
        self.0.io_thread.unpark();
        Ok(())
    }
}
impl Drop for Staged<'_> {
    fn drop(&mut self) {
        if !self.1 {
            self.0
                .shared
                .port
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .staged = None;
        }
    }
}
impl Drop for WirelessBusPeer {
    fn drop(&mut self) {
        if let Err(e) = self.shutdown() {
            eprintln!("RF peer shutdown: {e}");
        }
    }
}

impl fyrun_types::wireless::RadioPeer for WirelessBusPeer {
    type Station = crate::net::HostNet;
    fn address(&self) -> Address {
        self.address()
    }
    fn try_batch(&self, tx: Vec<Transmission>) -> Result<bool> {
        self.try_batch(tx)
    }
    fn try_recv(&self, queue: Queue) -> Result<Option<Reception>> {
        self.try_recv(queue)
    }
    fn connected_acl(&self) -> Result<bool> {
        self.stats().map(|s| s.connected_acl)
    }
    fn flush(&self, timeout: Duration) -> Result<()> {
        self.flush(timeout)
    }
}

impl fyrun_types::wireless::StationNetwork for crate::net::HostNet {
    fn link_up(&self) -> bool {
        self.link_up()
    }
    fn set_mac(&self, mac: Address) -> Result<()> {
        self.set_mac(mac)
    }
    fn try_send_frame(&self, frame: &[u8]) -> Result<bool> {
        Ok(matches!(self.send_frame(frame)?, crate::net::NetSend::Sent))
    }
    fn receive_frame(&self) -> Result<Option<Vec<u8>>> {
        self.receive_frame()
    }
}
