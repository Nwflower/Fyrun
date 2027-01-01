//! Disk flushing and PL011 TX streaming and scripted RX for `fyrun arm64`.
use super::snapshot::combine;
use super::vmapple::ScriptedRxStep;
use fyrun_machine_arm64::platform::{Pl011TxSink, pl011::Pl011};
use fyrun_machine_arm64::smp::VcpuWake;
use fyrun_types::{BlockBackend, VmmError};
use std::io::{self, BufWriter, Write};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use std::{collections::VecDeque, fs::File};

type Result<T> = std::result::Result<T, VmmError>;

const STDOUT_MAX_BYTES: usize = 1 << 20;
const STDOUT_CHUNK_BYTES: usize = 4096;
const STDOUT_JOIN_WAIT: Duration = Duration::from_millis(250);
const STDOUT_FINISH_TIMEOUT: Duration = Duration::from_secs(2);
const STDERR_DIAG_TIMEOUT: Duration = Duration::from_millis(250);
const LOG_BUF_BYTES: usize = 64 << 10;

fn write_stderr_bounded(msg: String, timeout: Duration) {
    let done = Arc::new((Mutex::new(false), Condvar::new()));
    let signal = Arc::clone(&done);
    if std::thread::Builder::new()
        .name("arm64-stderr-diag".into())
        .spawn(move || {
            let mut err = io::stderr().lock();
            let _ = err.write_all(msg.as_bytes());
            let _ = err.flush();
            *signal.0.lock().unwrap_or_else(|p| p.into_inner()) = true;
            signal.1.notify_all();
        })
        .is_ok()
    {
        let guard = done.0.lock().unwrap_or_else(|p| p.into_inner());
        let _ = done
            .1
            .wait_timeout_while(guard, timeout, |finished| !*finished)
            .unwrap_or_else(|p| p.into_inner());
    }
}

fn err(msg: impl ToString) -> VmmError {
    VmmError::Device(msg.to_string())
}

/// Flushes every writable attached disk and reports all errors without dropping the first.
pub(crate) fn flush_writable_disks(disks: &[Arc<dyn BlockBackend>]) -> Result<()> {
    let mut result = Ok(());
    for disk in disks {
        result = combine(result, disk.flush());
    }
    result
}

#[derive(Default)]
struct StdoutQueue {
    buf: VecDeque<u8>,
    in_flight: usize,
    closed: bool,
    done: bool,
    dropped_bytes: u64,
    write_err: Option<String>,
}

#[derive(Default)]
struct StdoutShared {
    q: Mutex<StdoutQueue>,
    cv: Condvar,
}

struct StdoutWorker {
    shared: Arc<StdoutShared>,
    handle: Option<JoinHandle<()>>,
}

impl StdoutWorker {
    fn spawn() -> Result<Self> {
        Self::spawn_with_writer(|slice| {
            let mut out = io::stdout().lock();
            let n = out.write(slice)?;
            if n > 0 {
                out.flush()?;
            }
            Ok(n)
        })
    }

    fn spawn_with_writer(
        mut writer: impl FnMut(&[u8]) -> io::Result<usize> + Send + 'static,
    ) -> Result<Self> {
        let shared = Arc::new(StdoutShared::default());
        let bg = Arc::clone(&shared);
        let handle = std::thread::Builder::new()
            .name("arm64-stdout".into())
            .spawn(move || {
                struct DoneGuard<'a>(&'a StdoutShared);
                impl Drop for DoneGuard<'_> {
                    fn drop(&mut self) {
                        self.0.q.lock().unwrap_or_else(|p| p.into_inner()).done = true;
                        self.0.cv.notify_all();
                    }
                }
                let _guard = DoneGuard(&bg);
                loop {
                    let chunk: Vec<u8> = {
                        let mut q = bg.q.lock().unwrap_or_else(|p| p.into_inner());
                        while q.buf.is_empty() && !q.closed {
                            q = bg.cv.wait(q).unwrap_or_else(|p| p.into_inner());
                        }
                        if q.buf.is_empty() {
                            break;
                        }
                        let take = q.buf.len().min(STDOUT_CHUNK_BYTES);
                        let bytes: Vec<u8> = q.buf.drain(..take).collect();
                        q.in_flight = q.in_flight.saturating_add(bytes.len());
                        bytes
                    };
                    let mut written = 0usize;
                    let mut write_err: Option<String> = None;
                    while written < chunk.len() {
                        match writer(&chunk[written..]) {
                            Ok(0) => {
                                write_err = Some("stdout write returned 0 bytes".into());
                                break;
                            }
                            Ok(n) => {
                                written += n;
                                let mut q = bg.q.lock().unwrap_or_else(|p| p.into_inner());
                                q.in_flight = q.in_flight.saturating_sub(n);
                            }
                            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                            Err(e) => {
                                write_err = Some(e.to_string());
                                break;
                            }
                        }
                    }
                    if let Some(msg) = write_err {
                        let mut q = bg.q.lock().unwrap_or_else(|p| p.into_inner());
                        q.in_flight = q.in_flight.saturating_sub(chunk.len() - written);
                        q.write_err.get_or_insert(msg);
                        q.buf.clear();
                        break;
                    }
                }
            })
            .map_err(|e| err(format!("spawn stdout writer: {e}")))?;
        Ok(Self {
            shared,
            handle: Some(handle),
        })
    }

    fn push(&self, bytes: &[u8]) {
        let mut q = self.shared.q.lock().unwrap_or_else(|p| p.into_inner());
        if q.write_err.is_some() || q.closed {
            return;
        }
        let avail = STDOUT_MAX_BYTES.saturating_sub(q.buf.len());
        let take = bytes.len().min(avail);
        if take > 0 {
            q.buf.extend(&bytes[..take]);
            self.shared.cv.notify_all();
        }
        if bytes.len() > take {
            q.dropped_bytes = q.dropped_bytes.saturating_add((bytes.len() - take) as u64);
        }
    }

    fn finish(self, drain_deadline: Option<Instant>) -> Result<()> {
        let wait = match drain_deadline {
            None => STDOUT_FINISH_TIMEOUT,
            Some(dl) => dl
                .saturating_duration_since(Instant::now())
                .clamp(STDOUT_JOIN_WAIT, STDOUT_FINISH_TIMEOUT),
        };
        self.finish_within(wait)
    }

    fn finish_within(mut self, wait: Duration) -> Result<()> {
        let (done, dropped, unwritten, write_err) = {
            let mut q = self.shared.q.lock().unwrap_or_else(|p| p.into_inner());
            q.closed = true;
            self.shared.cv.notify_all();
            let (q, _) = self
                .shared
                .cv
                .wait_timeout_while(q, wait, |st| !st.done)
                .unwrap_or_else(|p| p.into_inner());
            let unwritten = if q.done {
                0
            } else {
                q.buf.len().saturating_add(q.in_flight) as u64
            };
            (q.done, q.dropped_bytes, unwritten, q.write_err.clone())
        };
        if done
            && let Some(handle) = self.handle.take()
            && handle.join().is_err()
        {
            return Err(err("stdout writer thread panicked"));
        }
        if dropped > 0 || unwritten > 0 {
            write_stderr_bounded(
                format!(
                    "[fyrun] ARM64 stdout backpressure: dropped_bytes={dropped} unwritten_bytes={unwritten}\n"
                ),
                STDERR_DIAG_TIMEOUT,
            );
        }
        if let Some(msg) = write_err {
            return Err(err(format!("stdout write failed: {msg}")));
        }
        Ok(())
    }
}

#[derive(Default)]
struct SerialInner {
    rx: Option<Arc<RxShared>>,
    log: Option<BufWriter<File>>,
    pattern: Option<Vec<u8>>,
    matched: bool,
    tail: Vec<u8>,
    count: usize,
    sink_err: Option<String>,
}

/// Lossless PL011 TX sink: synchronous `BufWriter` log + rolling `--expect` + byte-bounded stdout.
pub(crate) struct SerialSink {
    inner: Mutex<SerialInner>,
    stdout: Option<StdoutWorker>,
    wake: Arc<VcpuWake>,
    on_match: Box<dyn Fn() + Send + Sync>,
}

pub(crate) struct SerialSummary {
    pub(crate) count: usize,
    pub(crate) matched: bool,
}

impl SerialSink {
    pub(crate) fn new(
        log: Option<File>,
        quiet: bool,
        pattern: Option<&str>,
        wake: Arc<VcpuWake>,
        on_match: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self> {
        let stdout = (!quiet).then(StdoutWorker::spawn).transpose()?;
        let inner = Mutex::new(SerialInner {
            log: log.map(|f| BufWriter::with_capacity(LOG_BUF_BYTES, f)),
            pattern: pattern.map(|s| s.as_bytes().to_vec()),
            ..Default::default()
        });
        Ok(Self {
            inner,
            stdout,
            wake,
            on_match: Box::new(on_match),
        })
    }

    pub(crate) fn attach_tx_sink(self: &Arc<Self>) -> Pl011TxSink {
        let me = Arc::clone(self);
        Arc::new(move |bytes: &[u8]| me.on_tx(bytes))
    }

    fn on_tx(&self, data: &[u8]) -> Result<()> {
        let (trigger_match, write_err) = {
            let mut st = self
                .inner
                .lock()
                .map_err(|_| err("serial sink lock poisoned"))?;
            if let Some(rx) = &st.rx {
                rx.observe(data);
            }
            let mut log_err = None;
            if let Some(writer) = &mut st.log
                && let Err(e) = writer.write_all(data)
            {
                let msg = format!("serial log write failed: {e}");
                st.sink_err.get_or_insert_with(|| msg.clone());
                log_err = Some(msg);
            }
            st.count = st.count.saturating_add(data.len());
            let mut newly_matched = false;
            if !st.matched
                && let Some(p) = st.pattern.clone()
            {
                st.tail.extend_from_slice(data);
                if st.tail.windows(p.len()).any(|s| s == p.as_slice()) {
                    st.matched = true;
                    newly_matched = true;
                }
                let keep = st.tail.len().saturating_sub(p.len().saturating_sub(1));
                st.tail.drain(..keep);
            }
            // Enqueue into the non-blocking in-memory stdout queue under the same lock
            // so multi-vCPU stdout and `--serial-log` preserve identical byte ordering.
            if let Some(stdout) = &self.stdout {
                stdout.push(data);
            }
            (newly_matched, log_err)
        };
        if let Some(msg) = write_err {
            self.wake.request_stop();
            return Err(err(msg));
        }
        if trigger_match {
            (self.on_match)();
            self.wake.request_stop();
        }
        Ok(())
    }

    pub(crate) fn finish(
        self,
        drain_deadline: Option<Instant>,
    ) -> Result<(SerialSummary, Result<()>)> {
        let (summary, log_res) = {
            let mut st = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            let mut res = st.sink_err.take().map_or(Ok(()), Err).map_err(err);
            if let Some(mut writer) = st.log.take()
                && let Err(e) = writer.flush()
                && res.is_ok()
            {
                res = Err(err(format!("serial log flush failed: {e}")));
            }
            (
                SerialSummary {
                    count: st.count,
                    matched: st.matched,
                },
                res,
            )
        };
        let stdout_res = self.stdout.map_or(Ok(()), |w| w.finish(drain_deadline));
        Ok((summary, combine(log_res, stdout_res)))
    }
}

#[derive(Default)]
struct RxQueue {
    steps: VecDeque<ScriptedRxStep>,
    ready: usize,
    tail: VecDeque<u8>,
    stop: bool,
}

#[derive(Default)]
struct RxShared {
    queue: Mutex<RxQueue>,
    cv: Condvar,
}

impl RxShared {
    // The ready prefix can grow while the worker delays a previous injection.
    fn observe(&self, data: &[u8]) {
        let mut q = self.queue.lock().unwrap_or_else(|p| p.into_inner());
        let RxQueue {
            steps, ready, tail, ..
        } = &mut *q;
        let mut input = data.iter();
        while let Some(step) = steps.get(*ready) {
            if let Some(pattern) = &step.pattern {
                loop {
                    let Some(&byte) = input.next() else { return };
                    if tail.len() == pattern.len() {
                        tail.pop_front();
                    }
                    tail.push_back(byte);
                    if *tail == *pattern {
                        tail.clear();
                        break;
                    }
                }
            }
            *ready += 1;
            self.cv.notify_one();
        }
    }

    fn inject(&self, uart: Arc<Pl011>, wake: Arc<VcpuWake>) -> Result<()> {
        loop {
            let q = self.queue.lock().unwrap_or_else(|p| p.into_inner());
            let mut q = self
                .cv
                .wait_while(q, |q| !q.stop && q.ready == 0 && !q.steps.is_empty())
                .unwrap_or_else(|p| p.into_inner());
            if q.stop {
                return Ok(());
            }
            let Some(step) = q.steps.pop_front() else {
                return Ok(());
            };
            q.ready -= 1;
            let (q, _) = self
                .cv
                .wait_timeout_while(q, step.delay, |q| !q.stop)
                .unwrap_or_else(|p| p.into_inner());
            if q.stop {
                return Ok(());
            }
            drop(q);
            if let Err(e) = uart.push_rx_bytes(&step.bytes) {
                wake.request_stop();
                return Err(e);
            }
            wake.notify_all(); // GIC only wakes on a newly raised interrupt.
        }
    }
}

pub(crate) struct RxWorker {
    shared: Arc<RxShared>,
    handle: Option<JoinHandle<Result<()>>>,
}

impl SerialSink {
    pub fn start_rx(
        &self,
        steps: VecDeque<ScriptedRxStep>,
        uart: Arc<Pl011>,
    ) -> Result<Option<RxWorker>> {
        if steps.is_empty() {
            return Ok(None);
        }
        let shared = Arc::new(RxShared::default());
        shared.queue.lock().unwrap_or_else(|p| p.into_inner()).steps = steps;
        shared.observe(&[]);
        self.inner
            .lock()
            .map_err(|_| err("serial sink lock poisoned"))?
            .rx = Some(shared.clone());
        let bg = shared.clone();
        let wake = self.wake.clone();
        let handle = std::thread::Builder::new()
            .name("arm64-pl011-rx".into())
            .spawn(move || bg.inject(uart, wake))
            .map_err(err)?;
        Ok(Some(RxWorker {
            shared,
            handle: Some(handle),
        }))
    }
}

impl RxWorker {
    pub fn finish(&mut self) -> Result<()> {
        let Some(handle) = self.handle.take() else {
            return Ok(());
        };
        self.shared
            .queue
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .stop = true;
        self.shared.cv.notify_all();
        handle.join().map_err(|_| err("PL011 RX worker panicked"))?
    }
}

impl Drop for RxWorker {
    fn drop(&mut self) {
        if let Err(e) = self.finish() {
            eprintln!("PL011 RX: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stdout_finish_bounds_wait_when_writer_blocks() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let bg = Arc::clone(&gate);
        let worker = StdoutWorker::spawn_with_writer(move |buf| {
            let guard = bg.0.lock().unwrap();
            drop(bg.1.wait_while(guard, |released| !*released).unwrap());
            Ok(buf.len())
        })
        .unwrap();
        worker.push(b"unread-pipe-bytes");
        let start = Instant::now();
        worker.finish_within(Duration::from_millis(80)).unwrap();
        assert!(start.elapsed() < Duration::from_secs(1));
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
    }
}
