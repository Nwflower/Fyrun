use super::process::Flow;
use super::tcp::MAX_TCP;
use std::io;
use std::net::{SocketAddrV4, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{Builder, JoinHandle};
use std::time::Duration;
use vmm_contracts::VmmError;

const WORKERS: usize = 4;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
type Job = (Flow, SocketAddrV4);
type Completion = (Flow, io::Result<TcpStream>);

pub(super) struct DialPool {
    jobs: Option<SyncSender<Job>>,
    results: Receiver<Completion>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl DialPool {
    pub fn new() -> Result<Self, VmmError> {
        let (jobs, rx) = mpsc::sync_channel::<Job>(MAX_TCP);
        let rx = Arc::new(Mutex::new(rx));
        let (tx, results) = mpsc::sync_channel(MAX_TCP);
        let mut pool = Self {
            jobs: Some(jobs),
            results,
            stop: Arc::new(AtomicBool::new(false)),
            threads: Vec::with_capacity(WORKERS),
        };
        for _ in 0..WORKERS {
            let rx = rx.clone();
            let tx = tx.clone();
            let stop = pool.stop.clone();
            let thread = Builder::new()
                .name("reims-host-net-dial".into())
                .spawn(move || {
                    loop {
                        // Only dequeue under the lock. All four connects may run in parallel.
                        let job = rx.lock().unwrap_or_else(|e| e.into_inner()).recv();
                        let Ok((flow, addr)) = job else { break };
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        let result = TcpStream::connect_timeout(&addr.into(), CONNECT_TIMEOUT);
                        // One completion per pending flow, at most MAX_TCP in the entire system.
                        if tx.send((flow, result)).is_err() {
                            break;
                        }
                    }
                })
                .map_err(|e| VmmError::Device(format!("spawn network dialer: {e}")))?;
            pool.threads.push(thread);
        }
        Ok(pool)
    }

    pub fn submit(&self, flow: Flow, addr: SocketAddrV4) -> Result<(), VmmError> {
        self.jobs
            .as_ref()
            .ok_or_else(|| VmmError::VmState("dial pool stopped".into()))?
            .try_send((flow, addr))
            .map_err(|e| VmmError::Device(format!("queue TCP dial: {e}")))
    }

    pub fn completed(&self) -> Option<Completion> {
        self.results.try_recv().ok()
    }

    pub fn shutdown(&mut self) -> Result<(), VmmError> {
        self.stop.store(true, Ordering::Release);
        self.jobs.take();
        let mut result = Ok(());
        for thread in self.threads.drain(..) {
            if thread.join().is_err() {
                result = Err(VmmError::Device("network dialer panicked".into()));
            }
        }
        result
    }
}

// Also covers partial pool construction and a failure to spawn the owning worker.
impl Drop for DialPool {
    fn drop(&mut self) {
        if let Err(e) = self.shutdown() {
            eprintln!("host network dialer cleanup: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pool_releases_every_thread_on_shutdown_and_drop() {
        for explicit in [true, false] {
            let mut pool = DialPool::new().unwrap();
            let flag = Arc::downgrade(&pool.stop);
            assert_eq!(flag.strong_count(), WORKERS + 1);
            if explicit {
                pool.shutdown().unwrap();
                assert_eq!(flag.strong_count(), 1);
            }
            drop(pool);
            assert_eq!(flag.strong_count(), 0);
        }
    }
}
