//! fw_cfg control/data and DMA windows. Register the two handlers separately.
mod catalog;
mod dma;
mod state;
use super::state::{bad_state, handled, lock};
pub use catalog::Catalog;
use catalog::Item;
pub use dma::DmaPorts;
use std::{
    collections::BTreeMap,
    sync::{Arc, Condvar, Mutex},
};
use vmm_contracts::{BusAccessResult as Bus, GuestMemory, IoPortHandler, VmmError};

pub const BASE: u16 = 0x510;
pub const DMA_BASE: u16 = 0x514;

#[derive(Clone)]
struct Stream {
    items: BTreeMap<u16, Item>,
    selector: u16,
    offset: u32,
    high: u32,
}
impl Stream {
    fn select(&mut self, selector: u16) {
        self.selector = selector;
        self.offset = 0;
    }
    fn peek(&self, dst: &mut [u8]) {
        let src = self
            .items
            .get(&self.selector)
            .and_then(|item| item.bytes.get(self.offset as usize..))
            .unwrap_or_default();
        let count = src.len().min(dst.len());
        dst[..count].copy_from_slice(&src[..count]);
        dst[count..].fill(0);
    }
}

struct Inner {
    paused: bool,
    /// A DMA operation temporarily owns the stream, including its writable files.
    stream: Option<Stream>,
}
pub struct FwCfg {
    memory: Arc<dyn GuestMemory>,
    state: Mutex<Inner>,
    drained: Condvar,
}
impl FwCfg {
    pub fn new(catalog: Catalog, memory: Arc<dyn GuestMemory>) -> Self {
        let stream = Stream {
            items: catalog.freeze(),
            selector: 0,
            offset: 0,
            high: 0,
        };
        Self {
            memory,
            state: Mutex::new(Inner {
                paused: false,
                stream: Some(stream),
            }),
            drained: Condvar::new(),
        }
    }
    pub fn dma_ports(self: &Arc<Self>) -> DmaPorts {
        DmaPorts(Arc::clone(self))
    }
    fn access(&self, f: impl FnOnce(&mut Stream)) -> Result<(), VmmError> {
        let mut state = lock(&self.state)?;
        if state.paused {
            return Err(bad_state());
        }
        f(state.stream.as_mut().ok_or_else(bad_state)?);
        Ok(())
    }
}
impl IoPortHandler for FwCfg {
    fn io_read(&self, offset: u16, data: &mut [u8]) -> Bus {
        if offset != 1 || data.len() != 1 {
            return Bus::Unmapped;
        }
        handled(self.access(|s| {
            s.peek(data);
            s.offset = s.offset.saturating_add(1);
        }))
    }
    fn io_write(&self, offset: u16, data: &[u8]) -> Bus {
        match (offset, data) {
            (0, &[a, b]) => handled(self.access(|s| s.select(u16::from_le_bytes([a, b])))),
            (1, [_]) => Bus::Handled,
            _ => Bus::Unmapped,
        }
    }
}
