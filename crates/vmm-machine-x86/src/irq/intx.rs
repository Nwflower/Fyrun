//! PCI INTx wired-OR sources, indexed by the same routing function as AML _PRT.
use crate::{
    Interrupts, Machine, Result, invalid, lock,
    vmstate::{bytes, state},
};
use std::{
    io::{Read, Write},
    sync::{Arc, Mutex},
};
use vmm_contracts::{IrqSink, MsiMessage, VmStateCodec};
use vmm_devices::{
    PciSlot,
    pc::routing::{self, SharedIrqLine},
};

struct Line {
    shared: SharedIrqLine,
    // On any one GSI a slot can have at most one pin (routing::gsi).
    slots: u32,
}
pub(crate) struct Intx {
    lines: [Mutex<Line>; 8],
    sink: Arc<dyn IrqSink>,
    irq: Arc<Interrupts>,
    pending: Mutex<Option<[u32; 8]>>,
}
impl Intx {
    pub fn validate_pending(&self) -> Result<()> {
        let saved = lock(&self.pending)?.ok_or_else(|| state("missing INTx payload"))?;
        for (i, slots) in saved.into_iter().enumerate() {
            if self.irq.intx_level(16 + i as u32)? != (slots != 0) {
                return Err(state("IOAPIC and PCI INTx disagree"));
            }
        }
        Ok(())
    }
    pub fn new(irq: &Arc<Interrupts>) -> Arc<Self> {
        // The LPC slot has no external PCI pin. Reserve its IOAPIC bit for the aggregate.
        let sink = irq.for_slot(PciSlot::Ich9Lpc as u8);
        Arc::new(Self {
            lines: std::array::from_fn(|i| {
                Mutex::new(Line {
                    shared: SharedIrqLine::new(16 + i as u32, sink.clone()),
                    slots: 0,
                })
            }),
            sink,
            irq: irq.clone(),
            pending: Mutex::new(None),
        })
    }
}
struct Pin {
    route: Arc<Intx>,
    slot: u8,
    gsi: u32,
}
impl IrqSink for Pin {
    fn set_gsi_level(&self, gsi: u32, high: bool) -> Result<()> {
        if self.gsi != gsi {
            return Err(invalid("PCI INTx GSI disagrees with _PRT"));
        }
        let mut line = lock(&self.route.lines[(gsi - 16) as usize])?;
        if high {
            line.slots |= 1 << self.slot;
        } else {
            line.slots &= !(1 << self.slot);
        }
        line.shared.set(u32::from(self.slot), high)
    }
    fn signal_msi(&self, msg: MsiMessage) -> Result<()> {
        self.route.sink.signal_msi(msg)
    }
}
impl Machine {
    /// Zero-based pin (INTA = 0). Clones of a given pin share a source identity.
    pub fn pci_irq(&self, slot: PciSlot, pin: u8) -> Result<(u32, Arc<dyn IrqSink>)> {
        let gsi = routing::slot_gsi(slot, pin)?;
        Ok((
            gsi,
            Arc::new(Pin {
                route: self.intx.clone(),
                slot: slot as u8,
                gsi,
            }),
        ))
    }
}
impl VmStateCodec for Intx {
    fn device_kind(&self) -> &'static str {
        "pci-intx"
    }
    fn instance_id(&self) -> String {
        "pci0".into()
    }
    fn state_version(&self) -> u32 {
        1
    }
    fn quiesce(&self) -> Result<()> {
        Ok(())
    }
    fn resume(&self) -> Result<()> {
        let Some(saved) = lock(&self.pending)?.take() else {
            return Ok(());
        };
        for (i, line) in self.lines.iter().enumerate() {
            let slots = saved[i];
            let gsi = 16 + i as u32;
            if self.irq.intx_level(gsi)? != (slots != 0) {
                return Err(state("IOAPIC and PCI INTx disagree"));
            }
            let shared = SharedIrqLine::new(gsi, self.sink.clone());
            for slot in 0..32 {
                if slots & (1 << slot) != 0 {
                    shared.set(slot, true)?;
                }
            }
            *lock(line)? = Line { slots, shared };
        }
        Ok(())
    }
    fn save_to(&self, w: &mut dyn Write) -> Result<()> {
        for line in &self.lines {
            let slots = lock(line)?.slots;
            w.write_all(&slots.to_le_bytes()).map_err(state)?;
        }
        Ok(())
    }
    fn load_from(&self, v: u32, r: &mut dyn Read) -> Result<()> {
        if v != 1 {
            return Err(state("unsupported PCI INTx version"));
        }
        // Section order is arbitrary. Rebuild shared lines only on resume,
        // once IOAPIC and its outstanding vectors have been restored.
        let mut saved = [0; 8];
        for (i, slots) in saved.iter_mut().enumerate() {
            *slots = u32::from_le_bytes(bytes(r)?);
            for slot in 0..32u8 {
                if *slots & (1 << slot) != 0
                    && !(0..4).any(|pin| routing::gsi(slot, pin) == Ok(16 + i as u32))
                {
                    return Err(state("invalid PCI INTx source"));
                }
            }
        }
        *lock(&self.pending)? = Some(saved);
        Ok(())
    }
}
