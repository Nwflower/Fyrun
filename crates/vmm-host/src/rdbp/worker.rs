use super::ring::{HostRings, Layout, Rings};
use super::*;
use crate::{ContainedProcess, HostEvent, IpcAddress, IpcListener, IpcStream, WaitOutcome};
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};
use vmm_contracts::{RDBP_ABI_MAJOR, RDBP_ABI_MINOR, rdbp_features};

const MAX_HELLO: usize = 4096;

fn validate(h: &RdbpHandshake) -> io::Result<()> {
    h.validate().map_err(invalid)?;
    if (h.abi_major, h.abi_minor) != (RDBP_ABI_MAJOR, RDBP_ABI_MINOR) {
        return Err(invalid("unsupported RDBP ABI"));
    }
    Ok(())
}

fn authenticate(
    stream: &mut IpcStream,
    child: &ContainedProcess,
    expected: &RdbpHandshake,
    timeout: Duration,
) -> io::Result<()> {
    stream.verify_peer(child)?;
    let start = Instant::now();
    let mut line = Vec::new();
    while line.len() < MAX_HELLO {
        let remaining = timeout
            .checked_sub(start.elapsed())
            .filter(|v| !v.is_zero())
            .ok_or(io::ErrorKind::TimedOut)?;
        stream.set_read_timeout(Some(remaining))?;
        let mut buf = [0; 512];
        let limit = buf.len().min(MAX_HELLO - line.len());
        let n = stream.read(&mut buf[..limit])?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        line.extend_from_slice(&buf[..n]);
        if line.contains(&b'\n') {
            if line.iter().position(|v| *v == b'\n') != Some(line.len() - 1) {
                return Err(invalid("unexpected bytes after handshake"));
            }
            let h = crate::parse_rdbp_handshake(std::str::from_utf8(&line).map_err(invalid)?)
                .map_err(invalid)?;
            if &h != expected {
                return Err(invalid("RDBP handshake mismatch"));
            }
            return Ok(());
        }
    }
    Err(invalid("RDBP handshake too long"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelState {
    Ready,
    Degraded,
}

/// Host-side supervisor. Call poll_health on the management thread, including
/// when no requests are outstanding. Submission never waits on the control pipe.
pub struct Worker {
    child: ContainedProcess,
    stream: IpcStream,
    rings: HostRings,
    submit_event: HostEvent,
    complete_event: HostEvent,
    batch: bool,
    pending: bool,
    state: ChannelState,
    failed: Vec<u64>,
}
impl Worker {
    /// The control plane passes the same local address to the worker via args.
    pub fn launch(
        path: &Path,
        sha256_hex: &str,
        args: impl IntoIterator<Item = impl AsRef<OsStr>>,
        address: &IpcAddress,
        mut expected: RdbpHandshake,
        epoch: u64,
        timeout: Duration,
    ) -> io::Result<Self> {
        validate(&expected)?;
        let listener = IpcListener::bind(address).map_err(io::Error::other)?;
        let child = artifact::spawn(path, sha256_hex, args)?;
        expected.worker_pid = child.pid();
        let mut stream = listener
            .accept_timeout(timeout)
            .map_err(io::Error::other)?
            .ok_or(io::ErrorKind::TimedOut)?;
        authenticate(&mut stream, &child, &expected, timeout)?;
        let rings = HostRings::create(&expected, epoch)?;
        let submit_event = HostEvent::new().map_err(io::Error::other)?;
        let complete_event = HostEvent::new().map_err(io::Error::other)?;
        stream.set_write_timeout(Some(timeout))?;
        stream.write_all(&epoch.to_le_bytes())?;
        rings.region().export_to(&child, &mut stream, true)?;
        submit_event.export_to(&child, &mut stream)?;
        complete_event.export_to(&child, &mut stream)?;
        Ok(Self {
            child,
            stream,
            rings,
            submit_event,
            complete_event,
            batch: expected.features & rdbp_features::BATCH_DOORBELL != 0,
            pending: false,
            state: ChannelState::Ready,
            failed: vec![],
        })
    }
    pub fn pid(&self) -> u32 {
        self.child.pid()
    }
    pub fn state(&self) -> ChannelState {
        self.state
    }
    fn ready(&self) -> io::Result<()> {
        if self.state == ChannelState::Degraded {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        Ok(())
    }
    /// Enqueue with a host-assigned ID, epoch, offset and length. In batch mode
    /// call flush once after the group, including after a partial WouldBlock.
    pub fn enqueue(&mut self, d: RdbpDescriptor, data: &[u8]) -> io::Result<RdbpDescriptor> {
        self.ready()?;
        let assigned = self.rings.submit(d, data)?;
        self.pending = true;
        if !self.batch {
            self.flush()?;
        }
        Ok(assigned)
    }
    pub fn submit(&mut self, d: RdbpDescriptor, data: &[u8]) -> io::Result<RdbpDescriptor> {
        let assigned = self.enqueue(d, data)?;
        self.flush()?;
        Ok(assigned)
    }
    pub fn flush(&mut self) -> io::Result<()> {
        self.ready()?;
        if self.pending {
            self.submit_event.signal().map_err(io::Error::other)?;
            self.pending = false;
        }
        Ok(())
    }
    pub fn try_complete(&mut self) -> io::Result<Option<Packet>> {
        self.ready()?;
        self.rings.take()
    }
    /// A wakeup is a hint. Drain try_complete until empty after each signal.
    pub fn wait_completion(&self, timeout: Duration) -> io::Result<WaitOutcome> {
        self.ready()?;
        self.complete_event
            .wait_timeout(timeout)
            .map_err(io::Error::other)
    }
    pub fn take_failed(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.failed)
    }
    pub fn poll_health(&mut self) -> io::Result<ChannelState> {
        if self.state == ChannelState::Ready {
            let alive = self.stream.idle().and_then(|idle| {
                if !idle {
                    return Ok(false);
                }
                Ok(self.child.try_wait().map_err(io::Error::other)?.is_none())
            });
            if !matches!(alive, Ok(true)) {
                self.shutdown()?;
                alive?;
            }
        }
        Ok(self.state)
    }
    /// Management thread only. Reaps the whole process tree before returning.
    pub fn shutdown(&mut self) -> io::Result<()> {
        if self.state == ChannelState::Ready {
            self.state = ChannelState::Degraded;
            self.failed = self.rings.fail_all();
        }
        self.child.terminate().map_err(io::Error::other)
    }
}

/// Worker-side endpoint. Keeps the control connection live until drop.
pub struct WorkerEndpoint {
    _stream: IpcStream,
    rings: Rings,
    submit_event: HostEvent,
    complete_event: HostEvent,
}

impl WorkerEndpoint {
    /// # Safety
    /// Connect only to the trusted supervisor. It must send a correctly sized
    /// fixed-length mapping and two events. Windows handle values must denote
    /// distinct, newly duplicated handles owned exclusively by this endpoint.
    pub unsafe fn connect(
        address: &IpcAddress,
        mut hello: RdbpHandshake,
        timeout: Duration,
    ) -> io::Result<Self> {
        hello.worker_pid = std::process::id();
        validate(&hello)?;
        let mut line = serde_json::to_vec(&hello).map_err(invalid)?;
        line.push(b'\n');
        if line.len() > MAX_HELLO {
            return Err(invalid("RDBP handshake too long"));
        }
        let mut stream = IpcStream::connect(address, timeout).map_err(io::Error::other)?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        stream.write_all(&line)?;
        let mut epoch = [0; 8];
        stream.read_exact(&mut epoch)?;
        #[cfg(windows)]
        // SAFETY: Trusted supervisor transfers unique owned handles in protocol order.
        let mut receive = || unsafe { stream.receive_resource() };
        #[cfg(target_os = "linux")]
        let mut receive = || stream.receive_fd();
        let layout = Layout::new(&hello)?;
        let region = SharedRegion::import(receive()?, layout.size()).map_err(io::Error::other)?;
        let submit_event = HostEvent::import(receive()?);
        let complete_event = HostEvent::import(receive()?);
        Ok(Self {
            _stream: stream,
            rings: Rings::new(layout, region, u64::from_le_bytes(epoch))?,
            submit_event,
            complete_event,
        })
    }
    pub fn wait_submission(&self, timeout: Duration) -> io::Result<WaitOutcome> {
        self.submit_event
            .wait_timeout(timeout)
            .map_err(io::Error::other)
    }
    pub fn try_request(&mut self) -> io::Result<Option<Packet>> {
        self.rings.next_request()
    }
    pub fn write_payload(&self, d: &RdbpDescriptor, data: &[u8]) -> io::Result<()> {
        self.rings.write_payload(d, data)
    }
    pub fn publish(&mut self, d: RdbpDescriptor) -> io::Result<()> {
        self.rings.complete(d)
    }
    pub fn signal(&self) -> io::Result<()> {
        self.complete_event.signal().map_err(io::Error::other)
    }
}
