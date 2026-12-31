use super::{invalid, state::lock};
use crate::PciSlot;
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
};
use vmm_contracts::{IrqSink, VmmError};

/// Zero-based pin (INTA = 0). Both AML routing and the PCI bus use this function.
pub fn gsi(slot: u8, pin: u8) -> Result<u32, VmmError> {
    if slot >= 32 || pin >= 4 {
        return Err(invalid("invalid slot or INTx pin"));
    }
    Ok(u32::from(match slot {
        0..=0x17 => 20 + ((slot + pin) & 3),
        0x18 | 0x1e => 20 + pin,
        _ => 16 + pin,
    }))
}
pub fn slot_gsi(slot: PciSlot, pin: u8) -> Result<u32, VmmError> {
    gsi(slot as u8, pin)
}

#[derive(Default)]
struct LineState {
    sources: BTreeSet<u32>,
    delivered: bool,
    publishing: bool,
}

pub struct SharedIrqLine {
    gsi: u32,
    sink: Arc<dyn IrqSink>,
    state: Mutex<LineState>,
}
impl SharedIrqLine {
    pub fn new(gsi: u32, sink: Arc<dyn IrqSink>) -> Self {
        Self {
            gsi,
            sink,
            state: Mutex::default(),
        }
    }
    /// Each device/pin pair owns a stable source ID. On delivery failure retry the same level.
    pub fn set(&self, source: u32, high: bool) -> Result<(), VmmError> {
        let mut state = lock(&self.state)?;
        if high {
            state.sources.insert(source);
        } else {
            state.sources.remove(&source);
        }
        if state.publishing {
            return Ok(());
        }
        while state.delivered == state.sources.is_empty() {
            state.publishing = true;
            let level = !state.sources.is_empty();
            drop(state);
            let result = self.sink.set_gsi_level(self.gsi, level);
            state = lock(&self.state)?;
            state.publishing = false;
            result?;
            state.delivered = level;
        }
        Ok(())
    }
}
