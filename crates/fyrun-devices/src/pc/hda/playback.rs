//! Host-only PCM. Only the playback thread touches the backend. Even an endpoint
//! that never becomes writable cannot hold up the guest's completion interrupt.
use super::Result;
use fyrun_types::{AudioBackend, AudioFormat, VmmError};
use std::{
    collections::VecDeque,
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[derive(Default)]
struct Queue {
    pcm: VecDeque<u8>,
    format: Option<AudioFormat>,
    completed: Option<(u64, u64)>,
    reset: bool,
    quit: bool,
}
#[derive(Default)]
struct Shared {
    queue: Mutex<Queue>,
    changed: Condvar,
}
impl Shared {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub(super) struct Playback {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
}
impl Playback {
    #[cfg(test)]
    pub fn queued_bytes(&self) -> usize {
        self.shared.lock().pcm.len()
    }

    pub fn new(backend: Option<Arc<dyn AudioBackend>>) -> Result<Self> {
        let shared = Arc::new(Shared::default());
        let worker = if let Some(backend) = backend {
            let state = shared.clone();
            Some(
                thread::Builder::new()
                    .name("hda-playback".into())
                    .spawn(move || run(&state, backend.as_ref()))
                    .map_err(|e| VmmError::Device(format!("spawn HDA playback: {e}")))?,
            )
        } else {
            None
        };
        Ok(Self { shared, worker })
    }
    pub fn enqueue(&self, format: AudioFormat, data: &[u8]) {
        if self.worker.is_none() {
            return;
        }
        let mut q = self.shared.lock();
        if q.format != Some(format) {
            if q.format.is_some() {
                q.reset = true;
            }
            q.pcm.clear();
            q.format = Some(format);
        }
        let capacity = 4 * format.sample_rate_hz as usize * frame_bytes(format);
        if q.pcm.len() + data.len() <= capacity {
            q.pcm.extend(data);
        }
        self.shared.changed.notify_one();
    }
    // Keep diagnostics off the vCPU too. Only the latest stop is relevant.
    pub fn completed(&self, frames: u64, ms: u64) {
        self.shared.lock().completed = Some((frames, ms));
        self.shared.changed.notify_one();
    }
    pub fn reset(&self, wait: bool) {
        let Some(worker) = &self.worker else { return };
        let mut q = self.shared.lock();
        q.pcm.clear();
        q.format = None;
        q.reset = true;
        self.shared.changed.notify_one();
        while wait && q.reset && !worker.is_finished() {
            q = self
                .shared
                .changed
                .wait_timeout(q, Duration::from_millis(50))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}
impl Drop for Playback {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            self.shared.lock().quit = true;
            self.shared.changed.notify_one();
            if worker.join().is_err() {
                eprintln!("HDA playback thread panicked");
            }
        }
    }
}
fn frame_bytes(format: AudioFormat) -> usize {
    usize::from(format.channels) * 2
}
fn close(backend: &dyn AudioBackend) {
    if let Err(e) = backend.close_stream() {
        eprintln!("HDA output close: {e}");
    }
}

pub(super) const LEAD: Duration = Duration::from_millis(40);

fn run(shared: &Shared, backend: &dyn AudioBackend) {
    // Fill most of the 50 ms shared WASAPI buffer before pacing writes.
    // A single 10 ms period can run dry during a Windows scheduler quantum.
    let mut opened = false;
    let mut unavailable = false;
    let mut next = Instant::now();
    let mut block = Vec::new();
    loop {
        let mut q = shared.lock();
        if let Some((frames, ms)) = q.completed.take() {
            drop(q);
            eprintln!("HDA DMA: {frames} frames in {ms} ms");
            continue;
        }
        if q.quit || q.reset {
            let quit = q.quit;
            drop(q);
            if opened {
                close(backend);
            }
            if quit {
                return;
            }
            opened = false;
            unavailable = false;
            shared.lock().reset = false;
            shared.changed.notify_all();
            continue;
        }
        // Keep the tail in the OS mixer alive beyond its last write (WASAPI 50 ms).
        let idle = q.pcm.is_empty();
        if idle && !opened {
            drop(shared.changed.wait(q).unwrap_or_else(|e| e.into_inner()));
            continue;
        }
        let deadline = if idle {
            next + Duration::from_millis(100)
        } else {
            next
        };
        if opened && Instant::now() < deadline {
            let delay = deadline.saturating_duration_since(Instant::now());
            drop(
                shared
                    .changed
                    .wait_timeout(q, delay)
                    .unwrap_or_else(|e| e.into_inner()),
            );
            continue;
        }
        if idle {
            drop(q);
            close(backend);
            opened = false;
            continue;
        }
        let Some(format) = q.format else { continue };
        if unavailable {
            q.pcm.clear();
            continue;
        }
        if !opened {
            drop(q);
            match backend.open_stream(format) {
                Ok(()) => {
                    opened = true;
                    next = Instant::now() - LEAD;
                }
                Err(e) => {
                    eprintln!("HDA output unavailable: {e}");
                    unavailable = true;
                }
            }
            continue;
        }
        // Copy only one 10 ms slice. Commit just the frames accepted, so a
        // short write or temporary backpressure never loses the suffix.
        let stride = frame_bytes(format);
        let rate = format.sample_rate_hz as usize;
        let count = q.pcm.len().min(rate / 100 * stride);
        block.clear();
        block.extend(q.pcm.range(..count));
        drop(q);
        match backend.write_frames(&block) {
            Ok(n) if n <= count / stride => {
                let mut q = shared.lock();
                if !q.reset {
                    q.pcm.drain(..n * stride);
                }
                let now = Instant::now();
                next = if n == 0 {
                    now + Duration::from_millis(2)
                } else {
                    next.max(now - LEAD)
                        + Duration::from_nanos((n as u64 * 1_000_000_000) / rate as u64)
                };
            }
            result => {
                eprintln!("HDA output write failed: {result:?}");
                close(backend);
                opened = false;
                unavailable = true;
            }
        }
    }
}
