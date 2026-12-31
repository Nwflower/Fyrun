//! Guest-initiated STREAM bridge. All local IPC runs outside the vCPU and state lock.
use fyrun_host::{IpcAddress, IpcStream};
use fyrun_types::{VmmError, VsockAddr, VsockBackend, VsockOp as Op, VsockPacket};
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const WINDOW: usize = 65536;
const CHUNK: usize = 4096;
const IO_WAIT: Duration = Duration::from_millis(5);
type Result<T> = std::result::Result<T, VmmError>;

/// Retain the backend's concrete type for the machine's snapshot barrier.
pub trait MachineVsockBackend: VsockBackend + std::any::Any {}
impl<T: VsockBackend + 'static> MachineVsockBackend for T {}

struct Flow {
    guest: VsockAddr,
    host: VsockAddr,
    generation: u64,
    ready: bool,
    response: bool,
    update: bool,
    requested: bool,
    shutdown: u32,
    eof: bool,
    tx: VecDeque<u8>,
    rx: VecDeque<u8>,
    forwarded: u32,
    sent: u32,
    credit: u32,
}

impl Flow {
    fn packet(&self, op: Op) -> VsockPacket {
        VsockPacket {
            src: self.host,
            dst: self.guest,
            op,
            flags: 0,
            buf_alloc: WINDOW as u32,
            fwd_cnt: self.forwarded,
            payload: Vec::new(),
        }
    }

    fn receive(&mut self, echo: bool) -> Option<VsockPacket> {
        if !self.ready {
            return None;
        }
        if std::mem::take(&mut self.response) {
            return Some(self.packet(Op::Response));
        }
        let source = if echo { &mut self.tx } else { &mut self.rx };
        let size = source.len().min(CHUNK).min(self.credit as usize);
        if size > 0 && self.shutdown & 1 == 0 {
            let data = source.drain(..size).collect();
            self.sent = self.sent.wrapping_add(size as u32);
            self.credit -= size as u32;
            if echo {
                self.forwarded = self.forwarded.wrapping_add(size as u32);
            }
            self.update = false;
            let mut packet = self.packet(Op::Rw);
            packet.payload = data;
            return Some(packet);
        }
        if !source.is_empty() && self.credit == 0 && self.shutdown & 1 == 0 && !self.requested {
            self.requested = true;
            return Some(self.packet(Op::CreditRequest));
        }
        if std::mem::take(&mut self.update) {
            return Some(self.packet(Op::CreditUpdate));
        }
        if self.eof && self.rx.is_empty() {
            let mut packet = self.packet(Op::Shutdown);
            packet.flags = 3;
            return Some(packet);
        }
        None
    }
}

#[derive(Default)]
struct Router {
    generation: u64,
    active: Option<Flow>,
    resets: VecDeque<VsockPacket>,
    stop: bool,
    paused: bool,
    in_flight: bool,
}

impl Router {
    fn reset_peer(&mut self, host: VsockAddr, guest: VsockAddr) {
        // Bound control traffic even if the guest never supplies an RX descriptor.
        if self.resets.len() == 64 {
            self.resets.pop_front();
        }
        self.resets.push_back(VsockPacket {
            src: host,
            dst: guest,
            op: Op::Rst,
            flags: 0,
            buf_alloc: 0,
            fwd_cnt: 0,
            payload: Vec::new(),
        });
    }

    fn send(&mut self, p: VsockPacket, echo: bool) {
        let same = self
            .active
            .as_ref()
            .is_some_and(|f| (f.guest, f.host) == (p.src, p.dst));
        if p.op == Op::Rst {
            if same {
                self.active = None;
            }
            return;
        }
        if p.op == Op::Request && p.dst.cid == 2 && self.active.is_none() {
            self.generation = self.generation.wrapping_add(1);
            self.active = Some(Flow {
                guest: p.src,
                host: p.dst,
                generation: self.generation,
                ready: echo,
                response: true,
                update: false,
                requested: false,
                shutdown: 0,
                eof: false,
                tx: VecDeque::new(),
                rx: VecDeque::new(),
                forwarded: 0,
                sent: 0,
                credit: p.buf_alloc,
            });
            return;
        }
        if same && let Some(f) = &mut self.active {
            f.credit = p.buf_alloc.saturating_sub(f.sent.wrapping_sub(p.fwd_cnt));
            if f.credit != 0 {
                f.requested = false;
            }
            match p.op {
                Op::Rw
                    if f.ready && f.shutdown & 2 == 0 && p.payload.len() <= WINDOW - f.tx.len() =>
                {
                    f.tx.extend(p.payload);
                    return;
                }
                Op::CreditUpdate => return,
                Op::CreditRequest => {
                    f.update = true;
                    return;
                }
                Op::Shutdown if (1..=3).contains(&p.flags) => {
                    f.shutdown |= p.flags;
                    if f.shutdown & 1 != 0 {
                        f.rx.clear();
                    }
                    if f.shutdown != 3 || (!echo && !f.tx.is_empty()) {
                        return;
                    }
                }
                _ => {}
            }
            self.active = None;
        }
        self.reset_peer(p.dst, p.src);
    }
}

#[derive(Default)]
struct Shared {
    router: Mutex<Router>,
    changed: Condvar,
}

impl Shared {
    // The pump enters here only after publishing the previous step's data,
    // EOF or reset. A paused pump keeps its stream but cannot begin more I/O.
    fn pump_step(&self) -> MutexGuard<'_, Router> {
        let mut state = self.router.lock().unwrap_or_else(|p| p.into_inner());
        state.in_flight = false;
        if state.paused {
            self.changed.notify_all();
            state = self
                .changed
                .wait_while(state, |s| s.paused && !s.stop)
                .unwrap_or_else(|p| p.into_inner());
        }
        state.in_flight = state.active.as_ref().is_some_and(|f| !f.eof);
        state
    }
}

pub struct StreamBridge {
    cid: u64,
    state: Arc<Shared>,
    pump: Option<JoinHandle<()>>,
}

impl StreamBridge {
    /// Without a local endpoint, provide a deterministic bounded in-memory echo stream.
    pub fn new(cid: u64, endpoint: Option<IpcAddress>) -> Result<Self> {
        if !(3..u64::MAX).contains(&cid) {
            return Err(VmmError::InvalidConfig("reserved vsock CID".into()));
        }
        let state = Arc::new(Shared::default());
        let pump = if let Some(address) = endpoint {
            let shared = state.clone();
            Some(
                thread::Builder::new()
                    .name("arm64-vsock".into())
                    .spawn(move || {
                        pump(&shared, address);
                    })
                    .map_err(|e| VmmError::Device(format!("vsock thread: {e}")))?,
            )
        } else {
            None
        };
        Ok(Self { cid, state, pump })
    }

    fn lock(&self) -> Result<MutexGuard<'_, Router>> {
        self.state
            .router
            .lock()
            .map_err(|_| VmmError::Device("vsock router poisoned".into()))
    }
    fn wake(&self) {
        if let Some(t) = &self.pump {
            t.thread().unpark();
        }
    }

    pub(in crate::platform) fn quiesce(&self) -> Result<()> {
        let mut state = self.lock()?;
        state.paused = true;
        // Release the router lock while the pump finishes bounded host I/O.
        let (mut state, _) = self
            .state
            .changed
            .wait_timeout_while(state, Duration::from_secs(2), |s| s.in_flight)
            .map_err(|_| VmmError::VmState("vsock router poisoned".into()))?;
        if state.in_flight
            || !state.resets.is_empty()
            || state.active.as_ref().is_some_and(|f| {
                !f.tx.is_empty()
                    || !f.rx.is_empty()
                    || f.response
                    || f.update
                    || f.eof
                    || f.shutdown == 3
            })
        {
            state.paused = false;
            self.state.changed.notify_all();
            return Err(VmmError::VmState(
                "vsock stream has pending work, retry after drain".into(),
            ));
        }
        Ok(())
    }

    pub(in crate::platform) fn resume(&self) -> Result<()> {
        self.lock()?.paused = false;
        self.state.changed.notify_all();
        Ok(())
    }
}

impl VsockBackend for StreamBridge {
    fn guest_cid(&self) -> u64 {
        self.cid
    }
    fn send_packet(&self, packet: VsockPacket) -> Result<()> {
        let mut state = self.lock()?;
        if state.paused {
            return Err(VmmError::VmState("vsock stream quiesced".into()));
        }
        state.send(packet, self.pump.is_none());
        self.wake();
        Ok(())
    }
    fn recv_packet(&self) -> Result<Option<VsockPacket>> {
        let mut state = self.lock()?;
        if state.paused {
            return Ok(None);
        }
        if let Some(rst) = state.resets.pop_front() {
            return Ok(Some(rst));
        }
        let packet = state
            .active
            .as_mut()
            .and_then(|f| f.receive(self.pump.is_none()));
        if packet.as_ref().is_some_and(|p| p.op == Op::Shutdown) {
            state.active = None;
        }
        Ok(packet)
    }
    fn reset(&self) -> Result<()> {
        let mut state = self.lock()?;
        state.active = None;
        state.resets.clear();
        self.wake();
        Ok(())
    }
}

impl Drop for StreamBridge {
    fn drop(&mut self) {
        self.state
            .router
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .stop = true;
        self.state.changed.notify_all();
        if let Some(t) = self.pump.take() {
            t.thread().unpark();
            if t.join().is_err() {
                eprintln!("vsock pump panicked");
            }
        }
    }
}

fn pump(shared: &Shared, address: IpcAddress) {
    loop {
        let next = {
            let state = shared.pump_step();
            if state.stop {
                return;
            }
            state
                .active
                .as_ref()
                .filter(|f| !f.eof)
                .map(|f| (f.generation, f.guest, f.host))
        };
        let Some((generation, guest, host)) = next else {
            thread::park();
            continue;
        };
        if let Err(e) = transfer(shared, &address, generation, guest, host) {
            let mut state = shared.router.lock().unwrap_or_else(|p| p.into_inner());
            if state
                .active
                .as_ref()
                .is_some_and(|f| f.generation == generation)
            {
                eprintln!("vsock stream: {e}");
                state.active = None;
                state.reset_peer(host, guest);
            }
        }
    }
}

fn transfer(
    shared: &Shared,
    address: &IpcAddress,
    generation: u64,
    guest: VsockAddr,
    host: VsockAddr,
) -> io::Result<()> {
    let mut stream =
        IpcStream::connect(address, Duration::from_millis(250)).map_err(io::Error::other)?;
    stream.set_read_timeout(Some(IO_WAIT))?;
    stream.set_write_timeout(Some(Duration::from_millis(100)))?;
    {
        let state = shared.router.lock().unwrap_or_else(|p| p.into_inner());
        if state.stop
            || state
                .active
                .as_ref()
                .is_none_or(|f| f.generation != generation)
        {
            return Ok(());
        }
    }
    let mut header = guest.cid.to_le_bytes().to_vec();
    header.extend(guest.port.to_le_bytes());
    header.extend(host.port.to_le_bytes());
    stream.write_all(&header)?;
    let mut buf = [0; CHUNK];
    loop {
        let (send, capacity) = {
            let mut state = shared.pump_step();
            if state.stop {
                return Ok(());
            }
            let Some(f) = state.active.as_mut().filter(|f| f.generation == generation) else {
                return Ok(());
            };
            f.ready = true;
            if f.shutdown == 3 && f.tx.is_empty() {
                state.active = None;
                state.reset_peer(host, guest);
                return Ok(());
            }
            let capacity = if f.shutdown & 1 == 0 {
                CHUNK.min(WINDOW - f.rx.len())
            } else {
                0
            };
            (
                f.tx.iter().take(CHUNK).copied().collect::<Vec<_>>(),
                capacity,
            )
        };
        if !send.is_empty() {
            stream.write_all(&send)?;
        }
        let read = if capacity == 0 {
            if send.is_empty() {
                thread::park_timeout(IO_WAIT);
            }
            None
        } else {
            match stream.read(&mut buf[..capacity]) {
                Ok(n) => Some(n),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::TimedOut
                            | io::ErrorKind::WouldBlock
                            | io::ErrorKind::Interrupted
                    ) =>
                {
                    None
                }
                Err(e) => return Err(e),
            }
        };
        let mut state = shared.router.lock().unwrap_or_else(|p| p.into_inner());
        let Some(f) = state.active.as_mut().filter(|f| f.generation == generation) else {
            return Ok(());
        };
        if !send.is_empty() {
            f.tx.drain(..send.len());
            f.forwarded = f.forwarded.wrapping_add(send.len() as u32);
            f.update = true;
        }
        if let Some(n) = read {
            if n == 0 {
                f.eof = true;
                return Ok(());
            }
            if f.shutdown & 1 == 0 {
                f.rx.extend(&buf[..n]);
            }
        }
    }
}
