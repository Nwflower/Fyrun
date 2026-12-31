use super::{PlatformEvent, PlatformEventSink, PmConfig, VirtualClock, state::*};
use std::{
    io::{Read, Write},
    sync::{Arc, Condvar, Mutex},
};
use vmm_contracts::{BusAccessResult as Bus, IoPortHandler, IrqSink, VmStateCodec, VmmError};

const POWER: u16 = 1 << 8;
const SLEEP: u16 = 1 << 13;
const SCI_EN: u16 = 1;
const SCI: u32 = 9;

#[derive(Default, Clone, Copy)]
struct Registers {
    status: u16,
    enable: u16,
    control: u16,
}
impl Registers {
    fn sci(self) -> bool {
        self.status & self.enable & POWER != 0
    }
}

#[derive(Default)]
struct Inner {
    regs: Registers,
    paused: bool,
    publishing: bool,
    delivered: bool,
    events: usize,
}
pub struct AcpiPm {
    config: PmConfig,
    clock: Arc<dyn VirtualClock>,
    irq: Arc<dyn IrqSink>,
    events: Arc<dyn PlatformEventSink>,
    state: Mutex<Inner>,
    drained: Condvar,
}
impl AcpiPm {
    pub fn new(
        config: PmConfig,
        clock: Arc<dyn VirtualClock>,
        irq: Arc<dyn IrqSink>,
        events: Arc<dyn PlatformEventSink>,
    ) -> Result<Self, VmmError> {
        config.validate()?;
        Ok(Self {
            config,
            clock,
            irq,
            events,
            state: Mutex::default(),
            drained: Condvar::new(),
        })
    }
    pub fn press_power_button(&self) -> Result<(), VmmError> {
        self.update(|r| {
            r.status |= POWER;
            false
        })
    }
    pub fn sci_asserted(&self) -> Result<bool, VmmError> {
        Ok(lock(&self.state)?.regs.sci())
    }
    fn update(&self, change: impl FnOnce(&mut Registers) -> bool) -> Result<(), VmmError> {
        let mut state = lock(&self.state)?;
        if state.paused {
            return Err(bad_state());
        }
        let off = change(&mut state.regs);
        if off {
            state.events += 1;
        }
        let publish = !state.publishing && state.delivered != state.regs.sci();
        if publish {
            state.publishing = true;
        }
        drop(state);
        let result = if publish { self.publish() } else { Ok(()) };
        if off {
            let event = self.events.signal(PlatformEvent::PowerOff);
            lock(&self.state)?.events -= 1;
            self.drained.notify_all();
            event?;
        }
        result
    }
    // One publisher coalesces concurrent changes, including reentrant sink callbacks.
    fn publish(&self) -> Result<(), VmmError> {
        let mut state = lock(&self.state)?;
        while state.delivered != state.regs.sci() {
            let level = state.regs.sci();
            drop(state);
            let result = self.irq.set_gsi_level(SCI, level);
            state = lock(&self.state)?;
            if let Err(e) = result {
                state.publishing = false;
                self.drained.notify_all();
                return Err(e);
            }
            state.delivered = level;
        }
        state.publishing = false;
        self.drained.notify_all();
        Ok(())
    }
    fn timer(&self) -> u32 {
        let ticks = u128::from(self.clock.now_ns()) * 3_579_545 / 1_000_000_000;
        ticks as u32
            & if self.config.timer_32bit {
                u32::MAX
            } else {
                0xff_ffff
            }
    }
}
impl IoPortHandler for AcpiPm {
    fn io_read(&self, offset: u16, data: &mut [u8]) -> Bus {
        let Ok(state) = lock(&self.state) else {
            return Bus::Fault;
        };
        if state.paused {
            return Bus::Fault;
        }
        let r = state.regs;
        drop(state);
        let value = match (offset, data.len()) {
            (0, 4) => u32::from(r.status) | (u32::from(r.enable) << 16),
            (0, 2) => u32::from(r.status),
            (2, 2) => u32::from(r.enable),
            // ACPI-only platform (FADT SMI_CMD == 0). SCI_EN is hardwired.
            (4, 2) => u32::from(r.control | SCI_EN),
            (8, 4) => self.timer(),
            _ => return Bus::Unmapped,
        };
        data.copy_from_slice(&value.to_le_bytes()[..data.len()]);
        Bus::Handled
    }
    fn io_write(&self, offset: u16, data: &[u8]) -> Bus {
        match (offset, data) {
            (0, &[a, b, c, d]) => handled(self.update(|r| {
                r.status &= !u16::from_le_bytes([a, b]);
                r.enable = u16::from_le_bytes([c, d]) & POWER;
                false
            })),
            (0 | 2 | 4, &[a, b]) => handled(self.update(|r| {
                let word = u16::from_le_bytes([a, b]);
                match offset {
                    0 => r.status &= !word,
                    2 => r.enable = word & POWER,
                    _ => {
                        r.control = word & !(SLEEP | SCI_EN);
                        return word & SLEEP != 0 && (word >> 10) & 7 == u16::from(self.config.s5);
                    }
                }
                false
            })),
            (8, [_, _, _, _]) => Bus::Handled,
            _ => Bus::Unmapped,
        }
    }
}
impl VmStateCodec for AcpiPm {
    fn device_kind(&self) -> &'static str {
        "acpi-pm"
    }
    fn instance_id(&self) -> String {
        "pm0".into()
    }
    fn state_version(&self) -> u32 {
        1
    }
    fn quiesce(&self) -> Result<(), VmmError> {
        let mut state = lock(&self.state)?;
        state.paused = true;
        while state.publishing || state.events != 0 {
            state = self.drained.wait(state).map_err(poisoned)?;
        }
        Ok(())
    }
    fn resume(&self) -> Result<(), VmmError> {
        let mut state = lock(&self.state)?;
        if state.publishing || state.events != 0 {
            return Err(bad_state());
        }
        state.paused = false;
        drop(state);
        self.update(|_| false)
    }
    fn save_to(&self, w: &mut dyn Write) -> Result<(), VmmError> {
        let state = lock(&self.state)?;
        if !state.paused || state.publishing || state.events != 0 {
            return Err(bad_state());
        }
        let r = state.regs;
        drop(state);
        for word in [r.status, r.enable, r.control] {
            write(w, &word.to_le_bytes())?;
        }
        Ok(())
    }
    fn load_from(&self, v: u32, r: &mut dyn Read) -> Result<(), VmmError> {
        if v != 1 {
            return Err(bad_state());
        }
        let regs = Registers {
            status: u16::from_le_bytes(read(r)?),
            enable: u16::from_le_bytes(read(r)?),
            control: u16::from_le_bytes(read(r)?) & !SCI_EN,
        };
        let mut state = lock(&self.state)?;
        if !state.paused
            || state.publishing
            || state.events != 0
            || (regs.status | regs.enable) & !POWER != 0
            || regs.control & SLEEP != 0
        {
            return Err(bad_state());
        }
        state.regs = regs;
        state.delivered = !regs.sci();
        Ok(())
    }
}

#[derive(Default)]
struct ResetState {
    latch: u8,
    paused: bool,
    in_flight: usize,
}

/// ICH9 RST_CNT, dispatched for byte accesses at 0xCF9 inside the PCI config range.
pub struct ResetPort {
    events: Arc<dyn PlatformEventSink>,
    state: Mutex<ResetState>,
    drained: Condvar,
}
impl ResetPort {
    const LATCH_MASK: u8 = 0x0a;
    pub fn new(events: Arc<dyn PlatformEventSink>) -> Self {
        Self {
            events,
            state: Mutex::default(),
            drained: Condvar::new(),
        }
    }

    fn write_control(&self, value: u8) -> Result<(), VmmError> {
        let mut state = lock(&self.state)?;
        if state.paused {
            return Err(bad_state());
        }
        if value & 4 == 0 {
            state.latch = value & Self::LATCH_MASK;
            return Ok(());
        }
        // The reset strobe does not modify the previously latched mode.
        state.in_flight += 1;
        drop(state);
        let result = self.events.signal(PlatformEvent::Reset);
        lock(&self.state)?.in_flight -= 1;
        self.drained.notify_all();
        result
    }
}
impl IoPortHandler for ResetPort {
    fn io_read(&self, offset: u16, data: &mut [u8]) -> Bus {
        let (0, [byte]) = (offset, data) else {
            return Bus::Unmapped;
        };
        let Ok(state) = lock(&self.state) else {
            return Bus::Fault;
        };
        if state.paused {
            return Bus::Fault;
        }
        *byte = state.latch;
        Bus::Handled
    }
    fn io_write(&self, offset: u16, data: &[u8]) -> Bus {
        match (offset, data) {
            (0, &[value]) => handled(self.write_control(value)),
            _ => Bus::Unmapped,
        }
    }
}

impl VmStateCodec for ResetPort {
    fn device_kind(&self) -> &'static str {
        "ich9-rst-cnt"
    }
    fn instance_id(&self) -> String {
        "cf9".into()
    }
    fn state_version(&self) -> u32 {
        1
    }
    fn quiesce(&self) -> Result<(), VmmError> {
        let mut state = lock(&self.state)?;
        state.paused = true;
        while state.in_flight != 0 {
            state = self.drained.wait(state).map_err(poisoned)?;
        }
        Ok(())
    }
    fn resume(&self) -> Result<(), VmmError> {
        let mut state = lock(&self.state)?;
        if state.in_flight != 0 {
            return Err(bad_state());
        }
        state.paused = false;
        Ok(())
    }
    fn save_to(&self, w: &mut dyn Write) -> Result<(), VmmError> {
        let state = lock(&self.state)?;
        if !state.paused || state.in_flight != 0 {
            return Err(bad_state());
        }
        let latch = state.latch;
        drop(state);
        write(w, &[latch])
    }
    fn load_from(&self, v: u32, r: &mut dyn Read) -> Result<(), VmmError> {
        if v != 1 {
            return Err(bad_state());
        }
        let [latch] = read(r)?;
        let mut state = lock(&self.state)?;
        if !state.paused || state.in_flight != 0 || latch & !Self::LATCH_MASK != 0 {
            return Err(bad_state());
        }
        state.latch = latch;
        Ok(())
    }
}
