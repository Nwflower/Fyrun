//! Only this FIFO owns the piece table. Native callbacks enqueue and return.
use super::{
    Host, HostSpan, ReimsGpuBackend, error, lock,
    mapping::{Mapping, Target},
};
use fyrun_memory::GuestMemoryManager;
use fyrun_types::{Gpa, SharedPoolSlice, VmmError};
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};
use std::thread::{Builder, JoinHandle};

pub(super) enum Work {
    Add(Gpa, HostSpan),
    Remove(Gpa, u64),
    Barrier(mpsc::Sender<()>),
}

pub(super) struct Queue {
    tx: Option<mpsc::Sender<Work>>,
    deferred: Vec<Work>,
}

impl Queue {
    pub fn new(tx: mpsc::Sender<Work>) -> Self {
        Self {
            tx: Some(tx),
            deferred: Vec::new(),
        }
    }

    pub fn close(&mut self) {
        self.tx.take();
        // The worker retires all installed pieces. Unpublished allocations
        // remain the backend's until destruction.
        self.deferred.clear();
    }

    pub fn submit(&self, work: Work) -> Result<(), VmmError> {
        self.tx
            .as_ref()
            .ok_or_else(|| error("pool stopped"))?
            .send(work)
            .map_err(error)
    }

    pub fn check_idle(&self) -> Result<(), VmmError> {
        if !self.deferred.is_empty() {
            return Err(error("GPU pool work arrived after quiesce"));
        }
        Ok(())
    }
}

impl Host {
    pub fn enqueue(&self, work: Work) {
        if !self.closed()
            && let Err(e) = self.send(work)
            && !self.closed()
        {
            self.fail(e);
        }
    }
    fn send(&self, work: Work) -> Result<(), VmmError> {
        let mut queue = lock(&self.queue)?;
        if self.closed() {
            return Err(error("pool closed"));
        }
        // Admission and the quiesce fence share the queue lock. A callback
        // cannot pass the pause check and enqueue behind the barrier.
        if self.paused() && !matches!(work, Work::Barrier(_)) {
            if let Some(stage) = lock(&self.restore)?.as_mut().filter(|s| s.local()) {
                stage.pool.push(work);
            } else {
                queue.deferred.push(work);
            }
            return Ok(());
        }
        queue.submit(work)
    }
    pub fn reopen(&self) -> Result<(), VmmError> {
        let mut queue = lock(&self.queue)?;
        for work in std::mem::take(&mut queue.deferred) {
            queue.submit(work)?;
        }
        self.paused.store(false, Ordering::Release);
        Ok(())
    }
    pub fn flush(&self) -> Result<(), VmmError> {
        let (tx, rx) = mpsc::channel();
        let timeout = *lock(&self.flush_timeout)?;
        self.send(Work::Barrier(tx))?;
        rx.recv_timeout(timeout).map_err(error)?;
        self.healthy()
    }
}

struct Piece {
    len: u64,
    // A refused add still needs a matching removal acknowledgement.
    mapping: Option<Mapping>,
}

struct Pool {
    host: Arc<Host>,
    mem: Arc<GuestMemoryManager>,
    backend: Arc<dyn ReimsGpuBackend>,
    start: Gpa,
    end: Gpa,
    pieces: BTreeMap<Gpa, Piece>,
}

pub(super) fn start(
    host: Arc<Host>,
    mem: Arc<GuestMemoryManager>,
    backend: Arc<dyn ReimsGpuBackend>,
    rx: mpsc::Receiver<Work>,
) -> Result<JoinHandle<Result<(), VmmError>>, VmmError> {
    let (start, size) = backend.pool_range();
    let end = start
        .checked_add(size)
        .ok_or_else(|| error("GPU pool overflow"))?;
    if size != 0
        && (start != host.config.pool_base
            || size > host.config.pool_size
            || !size.is_multiple_of(SharedPoolSlice::GPA_ALIGN))
    {
        return Err(error("backend pool outside configured window"));
    }
    let pool = Pool {
        host,
        mem,
        backend,
        start,
        end,
        pieces: BTreeMap::new(),
    };
    Builder::new()
        .name("reims-gpu-pool".into())
        .spawn(move || pool.run(rx))
        .map_err(error)
}

fn validate_piece(gpa: Gpa, span: HostSpan, start: Gpa, end: Gpa) -> Result<Gpa, VmmError> {
    span.validate()?;
    SharedPoolSlice {
        gpa,
        length: span.len,
    }
    .validate()?;
    gpa.checked_add(span.len)
        .filter(|limit| gpa >= start && *limit <= end)
        .ok_or_else(|| error("GPU pool piece outside backend range"))
}

// The native loader only adds pieces. Validate the complete batch against
// itself and active mappings before the first irreversible acknowledgement.
pub(super) fn validate_restore(live: &super::Live, batch: &[Work]) -> Result<(), VmmError> {
    if batch.is_empty() {
        return Ok(());
    }
    let (start, len) = live.backend.pool_range();
    let end = start
        .checked_add(len)
        .ok_or_else(|| error("GPU pool overflow"))?;
    let mut ranges = Vec::new();
    for (_, base, mapping) in live.mem.host_mappings()? {
        let limit = base
            .checked_add(mapping.byte_len)
            .ok_or_else(|| error("GPU range overflow"))?;
        ranges.push((base, limit));
    }
    for work in batch {
        let Work::Add(gpa, span) = *work else {
            return Err(error("invalid GPU pool callback during load"));
        };
        ranges.push((gpa, validate_piece(gpa, span, start, end)?));
    }
    ranges.sort_unstable();
    if ranges.windows(2).any(|pair| pair[1].0 < pair[0].1) {
        return Err(error("overlapping GPU restore mappings"));
    }
    Ok(())
}

impl Pool {
    fn add(&mut self, gpa: Gpa, span: HostSpan) -> Result<(), VmmError> {
        if self.pieces.contains_key(&gpa) {
            return Err(error("duplicate GPU pool add"));
        }
        let piece = self.pieces.entry(gpa).or_insert(Piece {
            len: span.len,
            mapping: None,
        });
        validate_piece(gpa, span, self.start, self.end)?;
        Mapping::install(
            &mut piece.mapping,
            &self.host,
            &self.mem,
            &self.backend,
            gpa,
            span,
            Target::Pool,
        )?;
        if let Err(e) = self.backend.pool_added(gpa) {
            Mapping::remove(&mut piece.mapping, &self.host, &self.mem, Target::Pool)
                .map_err(|undo| error(format!("{e}, pool rollback: {undo}")))?;
            return Err(e);
        }
        if self.host.hv.caps().async_gpa_prefault
            && let Some(token) = piece.mapping.as_ref().and_then(|m| m.token)
            && let Err(e) = self.host.hv.prefault_region(token, 0, span.len)
        {
            // Advisory only. The mapping is already usable and acknowledged.
            eprintln!("GPU pool prefault at {gpa:?} unavailable: {e}");
        }
        Ok(())
    }

    fn remove(&mut self, gpa: Gpa, len: u64) -> Result<(), VmmError> {
        let piece = self
            .pieces
            .get_mut(&gpa)
            .ok_or_else(|| error("unknown GPU pool remove"))?;
        if piece.len != len {
            return Err(error("GPU pool remove length mismatch"));
        }
        Mapping::remove(&mut piece.mapping, &self.host, &self.mem, Target::Pool)?;
        self.pieces.remove(&gpa);
        self.backend.pool_removed(gpa)
    }

    fn run(mut self, rx: mpsc::Receiver<Work>) -> Result<(), VmmError> {
        for work in rx {
            let result = match work {
                Work::Add(gpa, span) => self.add(gpa, span),
                Work::Remove(gpa, len) => self.remove(gpa, len),
                Work::Barrier(done) => {
                    // The waiter may have timed out. Its cancellation does not affect
                    // the outcome of the preceding add/remove operations.
                    let _ = done.send(());
                    continue;
                }
            };
            if let Err(e) = result {
                self.host.fail(e);
            }
        }
        let mut result = Ok(());
        let remaining: Vec<_> = self.pieces.iter().map(|(&g, p)| (g, p.len)).collect();
        for (gpa, len) in remaining {
            result = result.and(self.remove(gpa, len));
        }
        result
    }
}
