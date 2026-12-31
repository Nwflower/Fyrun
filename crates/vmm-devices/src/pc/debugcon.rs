use std::sync::{
    atomic::{AtomicU64, Ordering},
    mpsc::{Receiver, SyncSender, TrySendError, sync_channel},
};
use vmm_contracts::{BusAccessResult as Bus, IoPortHandler};

pub struct DebugCon {
    pub port: u16,
    tx: SyncSender<u8>,
    dropped: AtomicU64,
}
impl DebugCon {
    pub const DEFAULT_PORT: u16 = 0x402;
    pub fn new(port: u16, capacity: usize) -> (Self, Receiver<u8>) {
        let (tx, rx) = sync_channel(capacity);
        (
            Self {
                port,
                tx,
                dropped: AtomicU64::new(0),
            },
            rx,
        )
    }
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}
impl IoPortHandler for DebugCon {
    fn io_read(&self, offset: u16, data: &mut [u8]) -> Bus {
        if offset != 0 || data.len() != 1 {
            return Bus::Unmapped;
        }
        data[0] = 0xe9;
        Bus::Handled
    }
    fn io_write(&self, offset: u16, data: &[u8]) -> Bus {
        let (0, &[byte]) = (offset, data) else {
            return Bus::Unmapped;
        };
        match self.tx.try_send(byte) {
            Ok(()) => Bus::Handled,
            Err(TrySendError::Full(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                Bus::Handled
            }
            Err(TrySendError::Disconnected(_)) => Bus::Fault,
        }
    }
}
