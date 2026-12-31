use super::ring::{CaptureRing, MAX_BYTES, aligned};
use super::{HostAudioDirection as Direction, HostAudioFormat as Format, HostAudioStats as Stats};
use std::sync::{Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use vmm_contracts::VmmError;

type Result<T> = std::result::Result<T, VmmError>;

// Devices need not be Send. The factory, all native calls and Drop run on one thread.
pub(crate) trait AudioDevice {
    fn write(&mut self, pcm: &[u8]) -> Result<usize>;
    /// Consume at most one packet. False means no further progress is possible now.
    fn capture(&mut self, ring: &mut CaptureRing, stats: &mut Stats) -> Result<bool>;
    fn close(&mut self) -> Result<()>;
}

type Factory = dyn Fn(Direction, Format) -> Result<Box<dyn AudioDevice>> + Send;
enum Request {
    Call(Box<dyn FnOnce(&mut Worker) + Send>),
    Shutdown,
}

pub struct HostAudioStream {
    tx: mpsc::SyncSender<Request>,
    join: Mutex<Option<JoinHandle<Result<()>>>>,
}

fn disconnected() -> VmmError {
    VmmError::Device("host audio worker stopped".into())
}

impl HostAudioStream {
    pub(crate) fn spawn(
        factory: impl Fn(Direction, Format) -> Result<Box<dyn AudioDevice>> + Send + 'static,
    ) -> Result<Self> {
        let (tx, rx) = mpsc::sync_channel(0);
        let join = thread::Builder::new()
            .name("reims-host-audio".into())
            .spawn(move || Worker::run(rx, Box::new(factory)))
            .map_err(|e| VmmError::Device(format!("spawn audio worker: {e}")))?;
        Ok(Self {
            tx,
            join: Mutex::new(Some(join)),
        })
    }

    fn call<T: Send + 'static>(
        &self,
        op: impl FnOnce(&mut Worker) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let (reply, rx) = mpsc::sync_channel(1);
        self.tx
            .send(Request::Call(Box::new(move |worker| {
                if reply.send(op(worker)).is_err() {
                    eprintln!("host audio caller disconnected");
                }
            })))
            .map_err(|_| disconnected())?;
        rx.recv().map_err(|_| disconnected())?
    }

    /// Close the previous endpoint first. A failed replacement leaves the worker closed.
    pub fn open(&self, direction: Direction, format: Format) -> Result<()> {
        self.call(move |worker| {
            worker.close()?;
            format.validate()?;
            let device = (worker.factory)(direction, format)?;
            let ring = (direction == Direction::Input).then(|| CaptureRing::new(format));
            worker.active = Some(Active {
                device,
                ring,
                frame: format.frame_bytes(),
                error: None,
            });
            Ok(())
        })
    }

    /// Return frames accepted now. A partial frame is never submitted.
    pub fn write_frames(&self, pcm: &[u8]) -> Result<usize> {
        let data = pcm[..pcm.len().min(MAX_BYTES)].to_vec();
        self.call(move |worker| {
            let active = worker.active.as_mut().ok_or_else(closed)?;
            if active.ring.is_some() {
                return Err(VmmError::Device("cannot write to capture".into()));
            }
            let len = aligned(data.len(), active.frame);
            if len == 0 {
                return Ok(0);
            }
            let frames = active.device.write(&data[..len])?;
            let stats = &mut worker.stats;
            if frames == 0 {
                stats.output_buffer_full = stats.output_buffer_full.saturating_add(1);
            }
            stats.output_frames = stats.output_frames.saturating_add(frames as u64);
            Ok(frames)
        })
    }

    /// Return frames available now, leaving the unused destination suffix untouched.
    pub fn read_frames(&self, pcm: &mut [u8]) -> Result<usize> {
        let len = pcm.len();
        let (data, frames) = self.call(move |worker| {
            let active = worker.active.as_mut().ok_or_else(closed)?;
            active.poll(&mut worker.stats)?;
            let ring = active
                .ring
                .as_mut()
                .ok_or_else(|| VmmError::Device("cannot read from playback".into()))?;
            let data = ring.read(len);
            let frames = data.len() / active.frame;
            worker.stats.input_frames = worker.stats.input_frames.saturating_add(frames as u64);
            Ok((data, frames))
        })?;
        pcm[..data.len()].copy_from_slice(&data);
        Ok(frames)
    }

    pub fn stats(&self) -> Result<Stats> {
        self.call(|worker| Ok(worker.stats))
    }

    pub fn close(&self) -> Result<()> {
        self.call(Worker::close)
    }

    /// Serialize concurrent shutdown callers through the join, even on a close error.
    pub fn shutdown(&self) -> Result<()> {
        let mut guard = self.join.lock().unwrap_or_else(|e| e.into_inner());
        let Some(join) = guard.take() else {
            return Ok(());
        };
        let sent = self.tx.send(Request::Shutdown);
        join.join()
            .map_err(|_| VmmError::Device("audio worker panicked".into()))??;
        sent.map_err(|_| disconnected())
    }
}

impl Drop for HostAudioStream {
    fn drop(&mut self) {
        if let Err(e) = self.shutdown() {
            eprintln!("host audio shutdown: {e}");
        }
    }
}

fn closed() -> VmmError {
    VmmError::Device("host audio stream closed".into())
}

struct Active {
    device: Box<dyn AudioDevice>,
    ring: Option<CaptureRing>,
    frame: usize,
    error: Option<VmmError>,
}

impl Active {
    fn poll(&mut self, stats: &mut Stats) -> Result<()> {
        if let Some(error) = self.error.take() {
            return Err(error);
        }
        if let Some(ring) = &mut self.ring {
            // Even a continuously readable device must yield to lifecycle requests.
            for _ in 0..16 {
                if !self.device.capture(ring, stats)? {
                    break;
                }
            }
        }
        Ok(())
    }
}

struct Worker {
    factory: Box<Factory>,
    active: Option<Active>,
    stats: Stats,
}

impl Worker {
    fn run(rx: mpsc::Receiver<Request>, factory: Box<Factory>) -> Result<()> {
        let mut worker = Self {
            factory,
            active: None,
            stats: Stats::default(),
        };
        loop {
            let request = match &mut worker.active {
                Some(active) if active.ring.is_some() && active.error.is_none() => {
                    match rx.recv_timeout(Duration::from_millis(5)) {
                        Ok(request) => request,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            active.error = active.poll(&mut worker.stats).err();
                            continue;
                        }
                    }
                }
                _ => match rx.recv() {
                    Ok(request) => request,
                    Err(_) => break,
                },
            };
            match request {
                Request::Call(op) => op(&mut worker),
                Request::Shutdown => break,
            }
        }
        worker.close()
    }

    fn close(&mut self) -> Result<()> {
        let Some(mut active) = self.active.take() else {
            return Ok(());
        };
        let result = active.device.close();
        match (active.error, result) {
            (Some(error), Err(close)) => Err(VmmError::Device(format!("{error}; close: {close}"))),
            (Some(error), Ok(())) => Err(error),
            (None, result) => result,
        }
    }
}
