//! Local, ordered USB bus. One request/reply at a time on the wire. The
//! xHCI-facing end queues at most one unconsumed completion per endpoint.
use super::{
    HostUsbError as Error, HostUsbResult as Result, HostUsbSpeed as Speed,
    HostUsbTransfer as Transfer, HostUsbTransport, MAX_USB_TRANSFER,
};
use crate::{IpcAddress, IpcListener, IpcStream};
use std::{
    collections::BTreeMap,
    io::{self, Read, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(2);
const HOTPLUG: u8 = 1;
const UNPLUG: u8 = 2;
const RESET: u8 = 3;
const CANCEL: u8 = 4;
const CONTROL: u8 = 5;
const BULK: u8 = 6;
const INTERRUPT: u8 = 7;
const ISOCH: u8 = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Frame {
    op: u8,
    ep: u8,
    status: u8,
    len: usize,
    setup: [u8; 8],
}
impl Frame {
    fn new(op: u8, ep: u8, len: usize) -> Self {
        Self {
            op,
            ep,
            status: 0,
            len,
            setup: [0; 8],
        }
    }
    fn transfer(t: Transfer, len: usize) -> Self {
        let op = match t {
            Transfer::Control(_) => CONTROL,
            Transfer::Bulk(_) => BULK,
            Transfer::Interrupt(_) => INTERRUPT,
            Transfer::Isoch(_) => ISOCH,
        };
        let mut f = Self::new(op, t.endpoint(), len);
        if let Transfer::Control(s) = t {
            f.setup = s
        }
        f
    }
    fn input(self) -> bool {
        if self.op == CONTROL {
            self.setup[0] & 128 != 0
        } else {
            self.ep & 128 != 0
        }
    }
    fn send(self, s: &mut IpcStream, payload: &[u8]) -> Result<()> {
        if self.len > MAX_USB_TRANSFER {
            return Err(Error::Babble);
        }
        let mut bytes = Vec::with_capacity(20 + payload.len());
        bytes.extend(b"UCB1");
        bytes.extend([self.op, self.ep, self.status, 0]);
        bytes.extend((self.len as u32).to_le_bytes());
        bytes.extend(self.setup);
        bytes.extend(payload);
        let start = Instant::now();
        let mut rest = &bytes[..];
        while !rest.is_empty() {
            let n = transfer_chunk(start, |timeout| {
                s.set_write_timeout(Some(timeout))?;
                s.write(rest)
            })?;
            rest = &rest[n..];
        }
        Ok(())
    }
    fn read(s: &mut IpcStream, start: Instant) -> Result<Self> {
        let mut h = [0; 20];
        receive(s, &mut h, start)?;
        let len = u32::from_le_bytes([h[8], h[9], h[10], h[11]]) as usize;
        if &h[..4] != b"UCB1" || len > MAX_USB_TRANSFER || h[7] != 0 {
            return Err(Error::Protocol);
        }
        let mut setup = [0; 8];
        setup.copy_from_slice(&h[12..]);
        Ok(Self {
            op: h[4],
            ep: h[5],
            status: h[6],
            len,
            setup,
        })
    }
}
fn transfer_chunk(
    start: Instant,
    mut op: impl FnMut(Duration) -> io::Result<usize>,
) -> Result<usize> {
    loop {
        let timeout = TIMEOUT.saturating_sub(start.elapsed());
        if timeout.is_zero() {
            return Err(Error::Disconnected);
        }
        match op(timeout) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
            Ok(0) => return Err(Error::Disconnected),
            Ok(n) => return Ok(n),
        }
    }
}
fn receive(s: &mut IpcStream, mut bytes: &mut [u8], start: Instant) -> Result<()> {
    while !bytes.is_empty() {
        let n = transfer_chunk(start, |timeout| {
            s.set_read_timeout(Some(timeout))?;
            s.read(bytes)
        })?;
        bytes = &mut bytes[n..];
    }
    Ok(())
}
/// The caller drives the gadget from its own event loop. No detached server.
pub struct VirtualUsbCableGadget {
    stream: Option<IpcStream>,
}
impl VirtualUsbCableGadget {
    pub fn connect(address: &IpcAddress, speed: Speed, descriptors: &[u8]) -> Result<Self> {
        if descriptors.len() > MAX_USB_TRANSFER {
            return Err(Error::Babble);
        }
        let mut s = IpcStream::connect(address, TIMEOUT)?;
        Frame::new(HOTPLUG, speed as u8, descriptors.len()).send(&mut s, descriptors)?;
        Ok(Self { stream: Some(s) })
    }
    /// False means idle. After an unplug the peer must connect afresh.
    pub fn serve_one(&mut self, device: &mut dyn HostUsbTransport) -> Result<bool> {
        let mut s = self.stream.take().ok_or(Error::Disconnected)?;
        if s.idle()? {
            self.stream = Some(s);
            return Ok(false);
        }
        let start = Instant::now();
        let f = Frame::read(&mut s, start)?;
        if f.status != 0 || (f.op != CONTROL && f.setup != [0; 8]) {
            return Err(Error::Protocol);
        }
        let mut data = vec![0; f.len];
        let outcome = match f.op {
            UNPLUG if f.ep == 0 && f.len == 0 => device.unplug().map(|()| 0),
            RESET if f.ep == 0 && f.len == 0 => device.reset().map(|()| 0),
            CANCEL if f.len == 0 && matches!(f.ep,0..=15|129..=143|255) => {
                device.cancel((f.ep != 255).then_some(f.ep)).map(|()| 0)
            }
            _ => {
                let t = match f.op {
                    CONTROL if f.ep == 0 => Transfer::Control(f.setup),
                    BULK => Transfer::Bulk(f.ep),
                    INTERRUPT => Transfer::Interrupt(f.ep),
                    ISOCH => Transfer::Isoch(f.ep),
                    _ => return Err(Error::Protocol),
                };
                t.check(f.len)?;
                if !t.input() {
                    receive(&mut s, &mut data, start)?
                }
                device.transfer(t, &mut data)
            }
        };
        let (status, len) = match outcome {
            Ok(n) if n <= data.len() => (0, n),
            Err(Error::Nak) => (1, 0),
            Err(Error::Stall) => (2, 0),
            Ok(_) | Err(Error::Babble) => (3, 0),
            Err(Error::Transaction) => (4, 0),
            Err(e) => return Err(e),
        };
        let response = Frame { status, len, ..f };
        response.send(&mut s, if f.input() { &data[..len] } else { &[] })?;
        if f.op != UNPLUG {
            self.stream = Some(s)
        }
        Ok(true)
    }
}

type Completion = Result<(usize, Vec<u8>)>;
struct Job {
    frame: Frame,
    out: Vec<u8>,
    reply: SyncSender<Completion>,
}
struct Pending {
    frame: Frame,
    reply: Mutex<Receiver<Completion>>,
}

fn exchange(stream: &mut IpcStream, job: &Job) -> Completion {
    let f = job.frame;
    f.send(stream, &job.out)?;
    let start = Instant::now();
    let r = Frame::read(stream, start)?;
    if r.op != f.op
        || r.ep != f.ep
        || r.setup != f.setup
        || r.len > f.len
        || (r.status != 0 && r.len != 0)
    {
        return Err(Error::Protocol);
    }
    match r.status {
        0 => {
            let mut bytes = vec![0; if f.input() { r.len } else { 0 }];
            receive(stream, &mut bytes, start)?;
            Ok((r.len, bytes))
        }
        1 => Err(Error::Nak),
        2 => Err(Error::Stall),
        3 => Err(Error::Babble),
        4 => Err(Error::Transaction),
        _ => Err(Error::Protocol),
    }
}
fn worker(mut stream: IpcStream, jobs: Receiver<Job>, closed: Arc<AtomicBool>) {
    while let Ok(job) = jobs.recv() {
        if closed.load(Ordering::Acquire) {
            break;
        }
        let result = exchange(&mut stream, &job);
        let stop = job.frame.op == UNPLUG
            || matches!(
                result,
                Err(Error::Disconnected | Error::Protocol | Error::Host(_))
            );
        // Shutdown drops pending receivers. Do not start queued I/O after that.
        if job.reply.send(result).is_err() || stop {
            break;
        }
    }
    closed.store(true, Ordering::Release);
}

pub struct VirtualUsbCableHost {
    speed: Speed,
    descriptors: Vec<u8>,
    jobs: Option<SyncSender<Job>>,
    pending: BTreeMap<u8, Pending>,
    worker: Option<JoinHandle<()>>,
    closed: Arc<AtomicBool>,
}
impl VirtualUsbCableHost {
    pub fn accept(listener: &IpcListener, timeout: Duration) -> Result<Self> {
        let mut stream = listener.accept_timeout(timeout)?.ok_or(Error::Nak)?;
        let start = Instant::now();
        let f = Frame::read(&mut stream, start)?;
        if f.op != HOTPLUG || f.status != 0 || f.setup != [0; 8] {
            return Err(Error::Protocol);
        }
        let speed = match f.ep {
            1 => Speed::Full,
            2 => Speed::Low,
            3 => Speed::High,
            4 => Speed::Super,
            _ => return Err(Error::Protocol),
        };
        let mut descriptors = vec![0; f.len];
        receive(&mut stream, &mut descriptors, start)?;
        let (jobs, rx) = mpsc::sync_channel(32);
        let closed = Arc::new(AtomicBool::new(false));
        let flag = closed.clone();
        let thread = thread::Builder::new()
            .name("usb-cable".into())
            .spawn(move || worker(stream, rx, flag))?;
        Ok(Self {
            speed,
            descriptors,
            jobs: Some(jobs),
            pending: BTreeMap::new(),
            worker: Some(thread),
            closed,
        })
    }
    pub fn descriptors(&self) -> &[u8] {
        &self.descriptors
    }
    fn submit(&self, frame: Frame, data: &[u8]) -> Result<Receiver<Completion>> {
        let (reply, rx) = mpsc::sync_channel(1);
        let out = if frame.input() { vec![] } else { data.to_vec() };
        self.jobs
            .as_ref()
            .ok_or(Error::Disconnected)?
            .try_send(Job { frame, out, reply })
            .map_err(|e| match e {
                TrySendError::Full(_) => Error::Nak,
                TrySendError::Disconnected(_) => Error::Disconnected,
            })?;
        Ok(rx)
    }
    fn command(&mut self, op: u8, ep: u8) -> Result<()> {
        let reply = self.submit(Frame::new(op, ep, 0), &[])?;
        reply.recv().map_err(|_| Error::Disconnected)??;
        if op == CANCEL && ep != 255 {
            self.pending.remove(&ep);
        } else {
            self.pending.clear()
        }
        Ok(())
    }
    fn shutdown(&mut self) -> Result<()> {
        self.closed.store(true, Ordering::Release);
        self.pending.clear();
        self.jobs.take();
        if let Some(join) = self.worker.take() {
            join.join().map_err(|_| Error::Transaction)?
        }
        Ok(())
    }
}
impl Drop for VirtualUsbCableHost {
    fn drop(&mut self) {
        if let Err(e) = self.shutdown() {
            eprintln!("USB cable teardown: {e}")
        }
    }
}
impl HostUsbTransport for VirtualUsbCableHost {
    fn speed(&self) -> Speed {
        self.speed
    }
    fn hotplug(&mut self) -> Result<()> {
        if !self.closed.load(Ordering::Acquire) {
            Ok(())
        } else {
            Err(Error::Disconnected)
        }
    }
    fn unplug(&mut self) -> Result<()> {
        self.command(UNPLUG, 0).and(self.shutdown())
    }
    fn reset(&mut self) -> Result<()> {
        self.command(RESET, 0)
    }
    fn cancel(&mut self, ep: Option<u8>) -> Result<()> {
        if !matches!(ep,None|Some(0..=15|129..=143)) {
            return Err(Error::Stall);
        }
        self.command(CANCEL, ep.unwrap_or(255))
    }
    fn transfer(&mut self, t: Transfer, data: &mut [u8]) -> Result<usize> {
        t.check(data.len())?;
        let f = Frame::transfer(t, data.len());
        let (n, bytes) = if let Some(p) = self.pending.get_mut(&f.ep) {
            if p.frame != f {
                return Err(Error::Transaction);
            }
            let result = p
                .reply
                .get_mut()
                .map_err(|_| Error::Transaction)?
                .try_recv();
            if matches!(result, Err(TryRecvError::Empty)) {
                return Err(Error::Nak);
            }
            self.pending.remove(&f.ep);
            result.map_err(|_| Error::Disconnected)??
        } else {
            let rx = self.submit(f, data)?;
            // xHCI does not retry a missed isoch interval or Address Device.
            if matches!(t, Transfer::Isoch(_) | Transfer::Control([0, 5, ..])) {
                rx.recv().map_err(|_| Error::Disconnected)??
            } else {
                self.pending.insert(
                    f.ep,
                    Pending {
                        frame: f,
                        reply: Mutex::new(rx),
                    },
                );
                return Err(Error::Nak);
            }
        };
        if t.input() {
            data[..n].copy_from_slice(&bytes)
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_io_preserves_frame_deadline() {
        let start = Instant::now() - Duration::from_secs(1);
        let mut attempts = 0;
        let result = transfer_chunk(start, |remaining| {
            assert!(remaining <= Duration::from_secs(1));
            attempts += 1;
            if attempts == 1 {
                return Err(io::ErrorKind::Interrupted.into());
            }
            Ok(7)
        });
        assert_eq!(result, Ok(7));
        assert_eq!(attempts, 2);
        assert_eq!(
            transfer_chunk(Instant::now() - TIMEOUT, |_| Ok(7)),
            Err(Error::Disconnected)
        );
    }
}
