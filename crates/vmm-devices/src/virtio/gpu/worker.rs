//! Bounded wakeups. Descriptor ownership stays on this thread through retirement.
use super::*;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const FIRST_TOKEN: u32 = 1;

enum Request {
    Wake,
    Check,
    Save,
    Restore(Vec<u8>),
    Stop,
}
type Reply = SyncSender<Result<Vec<u8>>>;
type Message = (Request, Option<Reply>);
pub(in crate::virtio) struct Worker {
    tx: SyncSender<Message>,
    join: Option<JoinHandle<()>>,
}

fn stopped() -> VmmError {
    fault("GPU worker stopped")
}
fn panicked() -> VmmError {
    fault("GPU backend panicked")
}

impl Worker {
    pub fn wake(&self) -> Result<()> {
        match self.tx.try_send((Request::Wake, None)) {
            Ok(()) | Err(TrySendError::Full(_)) => Ok(()),
            Err(TrySendError::Disconnected(_)) => Err(stopped()),
        }
    }
    fn request(&self, req: Request) -> Result<Vec<u8>> {
        if self
            .join
            .as_ref()
            .is_some_and(|j| j.thread().id() == thread::current().id())
        {
            return Err(fault("recursive GPU migration"));
        }
        let (tx, rx) = sync_channel(1);
        self.tx.send((req, Some(tx))).map_err(|_| stopped())?;
        rx.recv().map_err(|_| stopped())?
    }
    pub fn check(&self) -> Result<()> {
        self.request(Request::Check).map(drop)
    }
    pub fn save(&self) -> Result<Vec<u8>> {
        self.request(Request::Save)
    }
    pub fn restore(&self, bytes: Vec<u8>) -> Result<()> {
        self.request(Request::Restore(bytes)).map(drop)
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        if let Some(join) = self.join.take() {
            // A callback can release the last external device reference.
            if join.thread().id() == thread::current().id() {
                return;
            }
            if self.tx.send((Request::Stop, None)).is_err() {
                eprintln!("GPU thread exited before shutdown");
            }
            if join.join().is_err() {
                eprintln!("GPU worker panicked during shutdown");
            }
        }
    }
}

pub(super) fn start(
    mem: Arc<dyn GuestMemory>,
    sink: Arc<dyn IrqSink>,
    gsi: u32,
    config: GpuDisplayConfig,
    make: impl FnOnce(FramePublisher) -> Result<Box<dyn VirtioGpuBackend>> + Send + 'static,
) -> Result<VirtioPci> {
    let (tx, rx) = sync_channel(1);
    let (ready, init) = sync_channel(1);
    let join = thread::Builder::new()
        .name("virtio-gpu".into())
        .spawn(move || {
            let frames = FramePublisher::new(config);
            let built = catch_unwind(AssertUnwindSafe(|| {
                let b = make(frames.clone())?;
                let info = Info::new(config, frames, b.as_ref())?;
                Ok((b, info))
            }))
            .unwrap_or_else(|_| Err(panicked()));
            let (backend, info) = match built {
                Ok(pair) => pair,
                Err(e) => {
                    if ready.send(Err(e)).is_err() {
                        eprintln!("GPU initialization receiver dropped");
                    }
                    return;
                }
            };
            let dev = VirtioPci::new(
                mem,
                sink,
                gsi,
                Backend::Gpu(info.clone()),
                Media::default(),
                2,
            );
            let owner = VirtioPci {
                mem: dev.mem.clone(),
                sink: dev.sink.clone(),
                gsi,
                backend: Backend::Gpu(info),
                state: dev.state.clone(),
                gpu_worker: None,
            };
            if ready.send(Ok(owner)).is_err() {
                return;
            }
            drop(ready);
            let mut engine = Engine {
                dev,
                backend,
                epoch: 0,
                fences: std::array::from_fn(|_| FenceQueue::new(FIRST_TOKEN)),
                next_token: FIRST_TOKEN,
            };
            if let Err(e) = engine.run(rx) {
                eprintln!("GPU worker stopped: {e}");
            }
        })
        .map_err(|e| fault(&e.to_string()))?;
    match init.recv().map_err(|_| stopped()).and_then(|r| r) {
        Ok(mut owner) => {
            owner.gpu_worker = Some(Worker {
                tx,
                join: Some(join),
            });
            Ok(owner)
        }
        Err(e) => {
            join.join().map_err(|_| panicked())?;
            Err(e)
        }
    }
}
struct Completion {
    chain: Chain,
    bytes: Vec<u8>,
    epoch: u64,
}
struct Engine {
    epoch: u64,
    dev: VirtioPci,
    backend: Box<dyn VirtioGpuBackend>,
    fences: [FenceQueue<Completion>; 2],
    next_token: u32,
}
impl Engine {
    fn run(&mut self, rx: Receiver<Message>) -> Result<()> {
        let mut wait = None;
        loop {
            let msg = match wait {
                None => match rx.recv() {
                    Ok(m) => m,
                    Err(_) => break,
                },
                Some(delay) => match rx.recv_timeout(delay) {
                    Ok(m) => m,
                    Err(RecvTimeoutError::Timeout) => (Request::Wake, None),
                    Err(RecvTimeoutError::Disconnected) => break,
                },
            };
            let (req, reply) = msg;
            if matches!(req, Request::Stop) {
                break;
            }
            if let Some(reply) = reply {
                let result = catch_unwind(AssertUnwindSafe(|| self.migrate(req)));
                let result = match result {
                    Ok(r) => r,
                    Err(_) => {
                        self.fail(panicked())?;
                        Err(panicked())
                    }
                };
                if reply.send(result).is_err() {
                    self.fail(fault("GPU migration receiver dropped"))?;
                }
                // An RPC can occupy the wake slot. Service coalesced notifications
                // before sleeping, but do not start a new poll during migration.
                let s = self.dev.lock()?;
                if !s.resetting && s.pending == 0 {
                    continue;
                }
            }
            let step =
                catch_unwind(AssertUnwindSafe(|| self.step())).unwrap_or_else(|_| Err(panicked()));
            wait = match step {
                Ok(delay) => delay,
                Err(e) => {
                    self.fail(e)?;
                    None
                }
            };
        }
        Ok(())
    }
    fn migrate(&mut self, req: Request) -> Result<Vec<u8>> {
        if self.fences.iter().any(|f| !f.is_empty()) {
            return Err(VmmError::VmState("GPU fences outstanding".into()));
        }
        self.backend.check_save_ready()?;
        match req {
            Request::Check => Ok(vec![]),
            Request::Save => self.backend.snapshot_2d(),
            Request::Restore(data) => {
                self.backend.restore_2d(&data, self.dev.mem.as_ref())?;
                Ok(vec![])
            }
            _ => Err(fault("GPU worker request")),
        }
    }
    fn fail(&mut self, e: VmmError) -> Result<()> {
        let mut s = self.dev.lock()?;
        // A reset queued while DMA/execute was in progress takes precedence.
        if s.resetting && s.epoch != self.epoch {
            return Ok(());
        }
        if s.resetting {
            s.reset_error = Some(e.clone());
        }
        s.gpu_error = Some(e);
        s.busy = false;
        s.resetting = false;
        s.pending = 0;
        s.regs.status |= NEEDS_RESET;
        s.regs.changed();
        drop(s);
        if let Err(e) = self.dev.deliver() {
            self.dev.lock()?.gpu_error = Some(e);
        }
        Ok(())
    }
    fn step(&mut self) -> Result<Option<Duration>> {
        let mut s = self.dev.lock()?;
        if s.paused {
            return Ok(None);
        }
        self.epoch = s.epoch;
        if s.resetting {
            drop(s);
            for f in &mut self.fences {
                f.reset()?;
            }
            self.backend.reset()?;
            self.next_token = FIRST_TOKEN;
            self.dev.finish_reset(Media::default())?;
            return Ok(None);
        }
        if !s.regs.running() {
            s.busy = self.fences.iter().any(|f| !f.is_empty());
            return Ok(None);
        }
        s.busy = true;
        let epoch = s.epoch;
        let features = s.regs.features;
        let pending = std::mem::take(&mut s.pending);
        drop(s);
        let dma = Dma {
            dev: &self.dev,
            epoch,
            features,
        };
        // Both queues share the renderer timeline and advance together on reset.
        // Retirements are scoped to one pass and never survive a reset.
        let generation = self.fences[0].generation();
        let mut retired = vec![];
        self.backend.poll(&mut retired)?;
        for fence in retired {
            if fence.generation != generation {
                continue;
            }
            for f in &mut self.fences {
                f.signal(fence);
            }
        }
        for i in [1, 0] {
            if pending & (1 << i) == 0 {
                continue;
            }
            let q = self.dev.lock()?.regs.queues[i];
            if !q.enabled || self.fences[i].count() >= q.size {
                continue;
            }
            dma.check()?;
            let Some(mut chain) = q.peek(&dma, self.fences[i].count())? else {
                continue;
            };
            dma.check()?;
            let (bytes, fence) =
                proto::process(self.backend.as_mut(), self.dev.gpu_info()?, &dma, i, &chain)?;
            dma.check()?;
            let token = self.next_token;
            let ready = if fence {
                self.next_token = token.wrapping_add(1);
                self.backend
                    .create_fence(FenceToken { generation, token })?
            } else {
                true
            };
            chain.input = Vec::new();
            self.fences[i].push_token(
                token,
                Completion {
                    chain,
                    bytes,
                    epoch,
                },
                ready,
            );
            self.dev.lock()?.pending |= 1 << i;
        }
        // A slow control fence must not delay cursor movement on the fast queue.
        for (i, fences) in self.fences.iter_mut().enumerate().rev() {
            while let Some(c) = fences.pop_signaled() {
                if c.epoch != epoch {
                    return Err(fault("stale GPU fence"));
                }
                let mut q = self.dev.lock()?.regs.queues[i];
                let signal = q.publish(&dma, vec![(c.chain, c.bytes)])?;
                let mut s = self.dev.lock()?;
                if s.epoch != epoch {
                    return Ok(Some(Duration::ZERO));
                }
                let live = &mut s.regs.queues[i];
                live.cursor = q.cursor;
                live.published = q.published;
                let vector = live.vector;
                if signal {
                    s.regs.irq.raise(vector, false);
                }
                s.pending |= 1 << i;
                drop(s);
                self.dev.deliver()?;
            }
        }
        let idle = self.backend.idle_poll();
        let mut s = self.dev.lock()?;
        if s.resetting || s.pending != 0 {
            return Ok(Some(Duration::ZERO));
        }
        s.busy = self.fences.iter().any(|f| !f.is_empty());
        if s.busy {
            Ok(Some(Duration::from_millis(1)))
        } else {
            Ok(idle)
        }
    }
}
impl VirtioPci {
    pub fn take_gpu_error(&self) -> Result<Option<VmmError>> {
        Ok(self.lock()?.gpu_error.take())
    }
}
