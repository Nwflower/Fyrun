//! MSI-X delivery is serialized separately from command execution. The owner
//! takes pending bits before calling the sink so reentrant completions survive.
use super::{COUNT, Lifecycle, NvmeController, NvmeState, Queues};
use vmm_contracts::{MsiMessage, VmmError};

pub(super) const TABLE: u64 = 0x2000;
pub(super) const PBA: u64 = 0x3000;

pub(super) struct Msix {
    pub table: [[u32; 4]; COUNT],
    pub pending: u32,
}

impl Default for Msix {
    fn default() -> Self {
        Self {
            table: [[0, 0, 0, 1]; COUNT],
            pending: 0,
        }
    }
}

impl Msix {
    pub fn read(&self, offset: u64) -> u32 {
        if offset == PBA {
            return self.pending;
        }
        let n = offset.wrapping_sub(TABLE) as usize;
        self.table.get(n / 16).map_or(0, |v| v[n % 16 / 4])
    }

    pub fn write(&mut self, offset: u64, value: u32) {
        let n = offset.wrapping_sub(TABLE) as usize;
        if let Some(v) = self.table.get_mut(n / 16) {
            let i = n % 16 / 4;
            v[i] = value & [!3, u32::MAX, u32::MAX, 1][i];
        }
    }
}

enum Signal {
    Level(bool),
    Message(u32, MsiMessage),
}

impl NvmeState {
    pub(super) fn intx_pending(&self) -> bool {
        !self.pci.msix_enabled()
            && self.mask & 1 == 0
            && self.queues.iter().any(Queues::pending_irq)
    }

    fn next_signal(&mut self) -> Option<Signal> {
        self.pci.interrupt_pending = self.intx_pending();
        let high = self.pci.interrupt_pending && !self.pci.intx_disabled();
        if self.irq_high != high {
            return Some(Signal::Level(high));
        }
        if !self.pci.msix_enabled() || self.pci.function_mask() || !self.pci.bus_master_enabled() {
            return None;
        }
        for (i, &[lo, hi, data, mask]) in self.msix.table.iter().enumerate() {
            let bit = 1 << i;
            if mask == 0 && self.msix.pending & bit != 0 {
                self.msix.pending &= !bit;
                return Some(Signal::Message(
                    bit,
                    MsiMessage {
                        address: u64::from(lo) | u64::from(hi) << 32,
                        data,
                    },
                ));
            }
        }
        None
    }
}

impl NvmeController {
    pub(super) fn update_irq(&self) -> Result<(), VmmError> {
        let mut state = self.state()?;
        if state.signaling || !matches!(state.lifecycle, Lifecycle::Running) {
            return Ok(());
        }
        while let Some(signal) = state.next_signal() {
            state.signaling = true;
            let epoch = state.epoch;
            drop(state);
            let result = match signal {
                Signal::Level(high) => self.irq.set_gsi_level(self.irq_gsi, high),
                Signal::Message(_, msg) => self.irq.signal_msi(msg),
            };
            state = self.state()?;
            state.signaling = false;
            self.drained.notify_all();
            match signal {
                Signal::Level(high) if result.is_ok() => state.irq_high = high,
                Signal::Message(bit, _)
                    if result.is_err() && epoch == state.epoch && state.pci.msix_enabled() =>
                {
                    state.msix.pending |= bit
                }
                _ => {}
            }
            result?;
        }
        Ok(())
    }
}
