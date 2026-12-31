use super::worker::{BATCH, Link};
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;
use vmm_contracts::VmmError;

pub(super) const MAX_FRAME: usize = 2048;
const CAPACITY: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetSend {
    Sent,
    WouldBlock,
}

/// Frame counts are from the guest's perspective. RX counts frames enqueued.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NetStats {
    pub tx_frames: u64,
    pub tx_would_block: u64,
    pub rx_frames: u64,
    pub rx_dropped: u64,
    pub errors: u64,
}

#[derive(Default)]
struct State {
    tx: VecDeque<Vec<u8>>,
    rx: VecDeque<Vec<u8>>,
    stopped: bool,
    mac: Option<[u8; 6]>,
    stats: NetStats,
    error: Option<VmmError>,
}

#[derive(Default)]
pub(super) struct Queues {
    state: Mutex<State>,
    wake: Condvar,
    pub tap_wake: std::sync::OnceLock<crate::HostEvent>,
}

impl State {
    fn check_link(&self) -> Result<(), VmmError> {
        if self.stopped {
            return Err(VmmError::VmState("network link is down".into()));
        }
        Ok(())
    }
}

impl Queues {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn send(&self, frame: &[u8]) -> Result<NetSend, VmmError> {
        if frame.is_empty() || frame.len() > MAX_FRAME {
            return Err(VmmError::InvalidConfig(format!(
                "invalid frame length {}",
                frame.len()
            )));
        }
        let mut state = self.lock();
        state.check_link()?;
        if state.tx.len() == CAPACITY {
            state.stats.tx_would_block += 1;
            return Ok(NetSend::WouldBlock);
        }
        if state.tx.is_empty()
            && let Some(wake) = self.tap_wake.get()
        {
            // The pump cannot observe the queue until this lock is released.
            wake.signal()?;
        }
        state.tx.push_back(frame.to_vec());
        state.stats.tx_frames += 1;
        self.wake.notify_one();
        Ok(NetSend::Sent)
    }

    pub fn receive(&self) -> Result<Option<Vec<u8>>, VmmError> {
        let mut state = self.lock();
        state.check_link()?;
        Ok(state.rx.pop_front())
    }

    pub fn set_mac(&self, mac: [u8; 6]) -> Result<(), VmmError> {
        if !super::config::valid_mac(mac) {
            return Err(VmmError::InvalidConfig(
                "expected a non-zero unicast guest MAC".into(),
            ));
        }
        let mut state = self.lock();
        state.check_link()?;
        state.mac = Some(mac);
        self.wake.notify_one();
        Ok(())
    }

    pub fn link_up(&self) -> bool {
        !self.lock().stopped
    }

    pub fn stats(&self) -> NetStats {
        self.lock().stats
    }

    pub fn take_error(&self) -> Option<VmmError> {
        self.lock().error.take()
    }

    pub fn stop(&self) {
        let mut state = self.lock();
        state.stopped = true;
        state.tx.clear();
        state.rx.clear();
        self.wake.notify_all();
        if let Some(wake) = self.tap_wake.get()
            && let Err(e) = wake.signal()
        {
            state.stats.errors += 1;
            state.error.get_or_insert(e);
        }
    }

    pub fn take_batch(
        &self,
        wait: Duration,
        frames: &mut Vec<Vec<u8>>,
        limit: usize,
    ) -> Option<Option<[u8; 6]>> {
        let (mut state, _) = self
            .wake
            .wait_timeout_while(self.lock(), wait, |s| {
                !s.stopped && s.tx.is_empty() && s.mac.is_none()
            })
            .unwrap_or_else(|e| e.into_inner());
        if state.stopped {
            return None;
        }
        let count = limit.min(state.tx.len());
        frames.extend(state.tx.drain(..count));
        Some(state.mac.take())
    }

    pub fn push_rx(&self, frame: Vec<u8>) -> bool {
        let mut state = self.lock();
        if state.stopped || state.rx.len() == CAPACITY || frame.len() > MAX_FRAME {
            state.stats.rx_dropped += 1;
            return false;
        }
        state.rx.push_back(frame);
        state.stats.rx_frames += 1;
        true
    }
}

impl Link for Arc<Queues> {
    fn next(&mut self, wait: Duration, frames: &mut Vec<Vec<u8>>) -> Option<Option<[u8; 6]>> {
        self.take_batch(wait, frames, BATCH)
    }

    fn emit(&mut self, frame: Vec<u8>) {
        self.push_rx(frame);
    }

    fn error(&mut self, error: VmmError) {
        let mut state = self.lock();
        state.stats.errors += 1;
        state.error.get_or_insert(error);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn both_directions_are_bounded() {
        let mut q = Arc::new(Queues::default());
        for i in 0..CAPACITY {
            assert_eq!(q.send(&[i as u8]), Ok(NetSend::Sent));
            q.emit(vec![i as u8]);
        }
        assert_eq!(q.send(&[0]), Ok(NetSend::WouldBlock));
        q.emit(vec![1]);
        assert_eq!(q.stats().rx_dropped, 1);
        let mut batch = Vec::new();
        q.next(Duration::ZERO, &mut batch);
        assert_eq!(batch.len(), BATCH);
        assert_eq!(q.send(&[0]), Ok(NetSend::Sent));
        for i in 0..CAPACITY {
            assert_eq!(q.receive(), Ok(Some(vec![i as u8])));
        }
        assert_eq!(q.receive(), Ok(None));
    }
}
