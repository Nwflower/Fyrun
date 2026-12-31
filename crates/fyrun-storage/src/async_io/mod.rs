use std::{
    collections::VecDeque,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Condvar, Mutex, MutexGuard, mpsc},
    thread::{self, JoinHandle},
};

use super::{
    AsyncBlockBackend, BlockBackend, BlockCaps, BlockCompletion, BlockOp, BlockRequest,
    BlockRequestId, VmmError, check_range, notifier::Notifier, read_only,
};
use fyrun_types::NotifierHandle;

#[cfg(windows)]
#[allow(unsafe_code)] // Owned OVERLAPPED operations and private completion port.
mod iocp;
#[cfg(target_os = "linux")]
#[allow(unsafe_code)] // Linux io_uring UAPI.
mod iouring;
#[cfg(any(windows, target_os = "linux"))]
pub(crate) mod native;
#[cfg(windows)]
use iocp as os;
#[cfg(target_os = "linux")]
use iouring as os;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AsyncIoDriverKind {
    WindowsIocp,
    LinuxIoUring,
    ThreadPoolFallback,
}

/// Preserve the concrete type until driver selection. The contracts trait
/// has no handle accessor, so an already erased backend uses its methods.
pub struct AsyncBlockSource(Arc<dyn BlockBackend>, Option<Arc<crate::RawImageBackend>>);

impl<T: BlockBackend + 'static> From<Arc<T>> for AsyncBlockSource {
    fn from(backend: Arc<T>) -> Self {
        let any: Arc<dyn std::any::Any + Send + Sync> = backend.clone();
        Self(backend, any.downcast().ok())
    }
}
impl From<Arc<dyn BlockBackend>> for AsyncBlockSource {
    fn from(backend: Arc<dyn BlockBackend>) -> Self {
        Self(backend, None)
    }
}

const CHUNK: usize = 64 * 1024;
const DEPTH: usize = 1024;
const MAX_WORKERS: usize = 64;

mod request;
use request::{Accepted, Owned, validate};

#[derive(Default)]
struct State {
    pending: VecDeque<Accepted>,
    running: usize,
    flushing: bool,
    closed: bool,
    ready: VecDeque<BlockCompletion>,
    notifier: Notifier,
    signal_error: Option<VmmError>,
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    idle: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn next(&self) -> Option<Accepted> {
        let mut state = self.lock();
        loop {
            if let Some(job) = state.pending.front() {
                // A flush is exclusive and cannot overtake earlier work, even across queues.
                let barrier = job.req.op == BlockOp::Flush;
                if !state.flushing && (!barrier || state.running == 0) {
                    state.flushing = barrier;
                    state.running += 1;
                    return state.pending.pop_front();
                }
            } else if state.closed {
                return None;
            }
            state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn run(&self, backend: &dyn BlockBackend) {
        let mut scratch = [0; CHUNK];
        while let Some(mut job) = self.next() {
            let status = catch_unwind(AssertUnwindSafe(|| job.execute(backend, &mut scratch)))
                .unwrap_or_else(|_| Err(VmmError::Storage("block backend panicked".into())));
            self.complete(job, status);
        }
    }

    fn complete(&self, job: Accepted, status: Result<usize, VmmError>) {
        let id = job.req.id;
        let queue_id = job.req.queue_id;
        if let Some(owned) = job.owned {
            // One slot, one send. Dropping the receiver relinquishes the
            // buffer only. The I/O result is always published below.
            drop(owned.return_to.send(owned.bytes));
        }
        drop(job.req);
        let mut state = self.lock();
        state.running -= 1;
        let barrier = state.flushing;
        state.flushing = false;
        state.ready.push_back(BlockCompletion {
            id,
            queue_id,
            status,
        });
        if let Err(error) = state.notifier.signal() {
            state.signal_error.get_or_insert(error);
        }
        if state.running == 0 {
            if state.pending.is_empty() {
                self.idle.notify_all();
            } else if barrier {
                self.changed.notify_all();
            } else {
                self.changed.notify_one();
            }
        }
    }
}

/// Up to 1024 queued, executing or completed but unpolled requests.
pub struct AsyncBlockEngine {
    caps: BlockCaps,
    backend: Arc<dyn BlockBackend>,
    shared: Arc<Shared>,
    workers: Vec<JoinHandle<()>>,
    kind: AsyncIoDriverKind,
    #[cfg(windows)]
    port: Option<Arc<os::Port>>,
}

pub type AsyncReadBlockEngine = AsyncBlockEngine;

impl AsyncBlockEngine {
    pub fn driver_kind(&self) -> AsyncIoDriverKind {
        self.kind
    }

    pub fn new(source: impl Into<AsyncBlockSource>, workers: usize) -> Result<Self, VmmError> {
        let AsyncBlockSource(backend, raw) = source.into();
        let caps = backend.caps();
        caps.validate()?;
        if caps.sector_size as usize > CHUNK {
            return Err(VmmError::Storage("sector exceeds worker buffer".into()));
        }
        if !(1..=MAX_WORKERS).contains(&workers) {
            return Err(VmmError::Storage("worker count must be 1..=64".into()));
        }
        let mut engine = Self {
            caps,
            backend,
            shared: Arc::new(Shared {
                state: Mutex::new(State {
                    pending: VecDeque::with_capacity(DEPTH),
                    ready: VecDeque::with_capacity(DEPTH),
                    ..State::default()
                }),
                changed: Condvar::new(),
                idle: Condvar::new(),
            }),
            workers: Vec::with_capacity(workers),
            kind: AsyncIoDriverKind::ThreadPoolFallback,
            #[cfg(windows)]
            port: None,
        };
        #[cfg(any(windows, target_os = "linux"))]
        if let Some(raw) = raw {
            let shared = engine.shared.clone();
            let (tx, rx) = mpsc::sync_channel(1);
            let handle = thread::Builder::new()
                .name("block-native".into())
                .spawn(move || {
                    let driver = raw
                        .async_file()
                        .and_then(|file| os::Driver::open(file, caps.read_only));
                    match driver {
                        Ok(Some(mut driver)) => {
                            #[cfg(windows)]
                            let binding = driver.port.clone();
                            #[cfg(target_os = "linux")]
                            let binding = ();
                            if tx.send(Ok(Some(binding))).is_ok() {
                                shared.run_native(&mut driver, &raw);
                            }
                        }
                        other => drop(tx.send(other.map(|_| None))),
                    }
                })
                .map_err(crate::raw::io_error)?;
            engine.workers.push(handle);
            if let Some(binding) = rx
                .recv()
                .map_err(|_| VmmError::Storage("native worker startup".into()))??
            {
                engine.kind = os::KIND;
                #[cfg(windows)]
                {
                    engine.port = Some(binding);
                }
                #[cfg(target_os = "linux")]
                let () = binding;
                return Ok(engine);
            }
        }
        for i in 0..workers {
            let shared = Arc::clone(&engine.shared);
            let backend = Arc::clone(&engine.backend);
            let handle = thread::Builder::new()
                .name(format!("block-io-{i}"))
                .spawn(move || shared.run(backend.as_ref()))
                .map_err(|e| VmmError::Storage(format!("spawn block worker: {e}")))?;
            engine.workers.push(handle);
        }
        Ok(engine)
    }

    fn admission(&self) -> Result<MutexGuard<'_, State>, VmmError> {
        let state = self.shared.lock();
        if state.closed {
            return Err(VmmError::Storage("block engine closed".into()));
        }
        if state.pending.len() + state.running + state.ready.len() >= DEPTH {
            return Err(VmmError::Storage("block queue full".into()));
        }
        Ok(state)
    }

    /// Submit an exclusive host buffer directly to the backend. On rejection
    /// the buffer stays intact. On acceptance it is moved out and returned on
    /// the receiver before publication, even on I/O failure. Poll for status.
    pub fn submit_owned(
        &self,
        id: BlockRequestId,
        queue_id: u16,
        op: BlockOp,
        offset: u64,
        buffer: &mut Vec<u8>,
    ) -> Result<mpsc::Receiver<Vec<u8>>, VmmError> {
        let req = BlockRequest {
            id,
            queue_id,
            op,
            offset,
            len: buffer.len() as u64,
            segments: Vec::new(),
        };
        validate(self.caps, &req, true)?;
        let (return_to, receiver) = mpsc::sync_channel(1);
        let mut state = self.admission()?;
        let owned = Owned {
            bytes: std::mem::take(buffer),
            return_to,
        };
        state.pending.push_back(Accepted {
            req,
            owned: Some(owned),
        });
        self.shared.changed.notify_one();
        Ok(receiver)
    }

    pub fn submit_read(
        &self,
        id: BlockRequestId,
        queue: u16,
        offset: u64,
        bytes: &mut Vec<u8>,
    ) -> Result<mpsc::Receiver<Vec<u8>>, VmmError> {
        self.submit_owned(id, queue, BlockOp::Read, offset, bytes)
    }

    pub fn submit_write(
        &self,
        id: BlockRequestId,
        queue: u16,
        offset: u64,
        bytes: &mut Vec<u8>,
        fua: bool,
    ) -> Result<mpsc::Receiver<Vec<u8>>, VmmError> {
        self.submit_owned(id, queue, BlockOp::Write { fua }, offset, bytes)
    }

    #[allow(unsafe_code)]
    pub fn submit_flush(&self, id: BlockRequestId, queue_id: u16) -> Result<(), VmmError> {
        // SAFETY: flush has no guest memory.
        unsafe {
            self.submit(BlockRequest {
                id,
                queue_id,
                op: BlockOp::Flush,
                offset: 0,
                len: 0,
                segments: Vec::new(),
            })
        }
    }

    #[allow(unsafe_code)]
    pub fn submit_discard(
        &self,
        id: BlockRequestId,
        queue_id: u16,
        offset: u64,
        len: u64,
    ) -> Result<(), VmmError> {
        // SAFETY: discard has no guest memory.
        unsafe {
            self.submit(BlockRequest {
                id,
                queue_id,
                op: BlockOp::Discard,
                offset,
                len,
                segments: Vec::new(),
            })
        }
    }

    pub fn drain_completions(&self, out: &mut Vec<BlockCompletion>) -> Result<usize, VmmError> {
        self.drain()?;
        self.poll_completions(out)
    }

    /// Stop admission, cancel queued requests and request cancellation of
    /// outstanding Windows operations. Already completed I/O may still succeed.
    pub fn cancel(&self) -> Result<(), VmmError> {
        let queued = {
            let mut state = self.shared.lock();
            state.closed = true;
            state.running += state.pending.len();
            std::mem::take(&mut state.pending)
        };
        self.shared.changed.notify_all();
        for job in queued {
            self.shared.complete(
                job,
                Err(VmmError::Storage("block request cancelled".into())),
            );
        }
        #[cfg(windows)]
        if let Some(port) = &self.port {
            port.cancel()?;
        }
        Ok(())
    }

    /// Join all workers and append all remaining completions, including
    /// failures, even if the final backend flush or notifier fails.
    pub fn shutdown(mut self, out: &mut Vec<BlockCompletion>) -> Result<(), VmmError> {
        let result = self.stop();
        out.extend(self.shared.lock().ready.drain(..));
        result
    }

    fn stop(&mut self) -> Result<(), VmmError> {
        let mut result = self.drain();
        {
            let mut state = self.shared.lock();
            state.closed = true;
            if let Some(signal) = state.signal_error.take() {
                result = Err(VmmError::Storage(format!(
                    "final notifier: {signal:?}, drain={result:?}"
                )));
            }
        }
        self.shared.changed.notify_all();
        #[cfg(windows)]
        if let Some(port) = &self.port
            && let Err(e) = port.cancel()
        {
            result = Err(VmmError::Storage(format!(
                "IOCP shutdown: {e:?}, drain={result:?}"
            )));
        }
        for handle in self.workers.drain(..) {
            if handle.join().is_err() {
                result = Err(VmmError::Storage(format!(
                    "abnormal block worker exit, drain={result:?}"
                )));
            }
        }
        result
    }

    /// Duplicate a live host event into the notifier binding.
    pub fn bind_host_event(&self, event: &fyrun_host::HostEvent) -> Result<(), VmmError> {
        self.set_completion_notifier(Some(event.notifier_handle()))
    }

    /// Reports the current mock binding and its signal count since registration.
    pub fn mock_signals(&self) -> Option<(u64, u64)> {
        match self.shared.lock().notifier {
            Notifier::Mock(id, count) => Some((id, count)),
            _ => None,
        }
    }
}

impl AsyncBlockBackend for AsyncBlockEngine {
    fn caps(&self) -> BlockCaps {
        self.caps
    }

    fn set_completion_notifier(&self, notifier: Option<NotifierHandle>) -> Result<(), VmmError> {
        let replacement = Notifier::new(notifier)?;
        self.shared.lock().notifier = replacement;
        Ok(())
    }

    #[allow(unsafe_code)] // The contract requires pinned guest mappings through completion.
    unsafe fn submit(&self, req: BlockRequest) -> Result<(), VmmError> {
        validate(self.caps, &req, false)?;
        let mut state = self.admission()?;
        state.pending.push_back(Accepted { req, owned: None });
        self.shared.changed.notify_one();
        Ok(())
    }

    fn poll_completions(&self, out: &mut Vec<BlockCompletion>) -> Result<usize, VmmError> {
        let mut state = self.shared.lock();
        if let Some(error) = state.signal_error.take() {
            return Err(error);
        }
        let count = state.ready.len();
        out.extend(state.ready.drain(..));
        Ok(count)
    }

    fn drain(&self) -> Result<(), VmmError> {
        let mut state = self.shared.lock();
        while state.running != 0 || !state.pending.is_empty() {
            state = self
                .shared
                .idle
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
        }
        drop(state);
        if !self.caps.read_only && self.caps.supports_flush {
            catch_unwind(AssertUnwindSafe(|| self.backend.flush()))
                .map_err(|_| VmmError::Storage("block backend panicked during drain".into()))??;
        }
        self.shared.lock().signal_error.take().map_or(Ok(()), Err)
    }
}

impl Drop for AsyncBlockEngine {
    fn drop(&mut self) {
        if self.workers.is_empty() {
            return;
        }
        if let Err(e) = self.stop() {
            eprintln!("fyrun-storage: final drain: {e:?}");
        }
        let state = self.shared.lock();
        if !state.ready.is_empty() {
            let failed = state.ready.iter().filter(|c| c.status.is_err()).count();
            eprintln!(
                "fyrun-storage: {} unpolled completions ({failed} failed) at drop",
                state.ready.len()
            );
        }
    }
}
