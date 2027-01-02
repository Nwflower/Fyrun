use super::{
    Result, UsbDeviceBackend, UsbKeyboard, UsbTablet, XHCI_BAR0_SIZE, XhciPciConfig,
    backend::Device, context::Slot, event::EventRing, fault, regs::*, td::Td,
};
use fyrun_types::{BusAccessResult as Bus, GuestMemory, IrqSink, MmioHandler};
use std::sync::{
    Arc, Condvar, Mutex, MutexGuard,
    atomic::{AtomicBool, AtomicU16, Ordering},
};

use std::{
    collections::VecDeque,
    thread::{self, ThreadId},
};

type Work = Box<dyn FnOnce(&XhciController, &mut Engine) -> Result<()> + Send>;

#[derive(Default)]
pub(super) struct Shared {
    pub engine: Option<Box<Engine>>,
    pub visible: Registers,
    pub frozen: bool,
    pub restore_irq: bool,
    queue: VecDeque<Work>,
    run_changed: Option<Arc<dyn Fn() + Send + Sync>>,
    pub(super) owner: Option<ThreadId>,
}

pub struct XhciController {
    state: Mutex<Shared>,
    pub(super) idle: Condvar,
    reset_pending: AtomicBool,
    pub(super) keyboard_ports: AtomicU16,
    pub(super) conditional_intr_mapping: bool,
    pub(super) mem: Arc<dyn GuestMemory>,
    pub(super) irq: Arc<dyn IrqSink>,
    pub(super) gsi: u32,
}

pub(in crate::usb) struct Engine {
    pub regs: Registers,
    pub rings: [EventRing; 16],
    pub td: Td,
    pub commands_pending: bool,
    pub blocked: Option<u8>,
    pub events: VecDeque<super::event::Posted>,
    pub slots: [Option<Box<Slot>>; 64],
    pub devices: [Option<Device>; 14],
    pub reset_remaining: [u32; 14],
}
impl Default for Engine {
    fn default() -> Self {
        Self {
            regs: Registers::default(),
            rings: std::array::from_fn(|_| EventRing::default()),
            td: Td::new(),
            commands_pending: false,
            blocked: None,
            events: VecDeque::with_capacity(super::event::MAX_BACKLOG),
            slots: std::array::from_fn(|_| None),
            devices: std::array::from_fn(|_| None),
            reset_remaining: [0; 14],
        }
    }
}
impl Engine {
    pub fn reset(&mut self) -> Result<()> {
        let mut regs = Registers {
            pci: self.regs.pci,
            ..Registers::default()
        };
        for (new, old) in regs.intrs.iter_mut().zip(self.regs.intrs) {
            new.vector = old.vector;
        }
        self.commands_pending = false;
        self.rings.fill_with(EventRing::default);
        self.blocked = None;
        self.events.clear();
        self.slots.fill_with(|| None);
        self.reset_remaining = [0; 14];
        let mut result = Ok(());
        for (p, d) in self.devices.iter_mut().enumerate() {
            if let Some(d) = d {
                let backend = d.backend();
                if backend.cancel(None).and_then(|()| backend.reset()).is_err() {
                    result = Err(fault("backend reset failed"));
                    regs.sts |= 4; // USBSTS.HSE, backend failure, no event DMA fault
                }
                regs.attached(p, backend.speed() as u32);
                regs.ports[p][0] |= CSC;
            }
        }
        self.regs = regs;
        result
    }
    pub(super) fn retry(&mut self, hc: &XhciController, p: usize) -> Result<()> {
        if self.blocked.is_some() || self.regs.cmd & 1 == 0 || !self.regs.pci.bus_master_enabled() {
            return Ok(());
        }
        for i in 0..64 {
            if self.slots[i].as_ref().is_none_or(|s| s.port != p as u8 + 1) {
                continue;
            }
            for ep in 1..32 {
                if self.blocked.is_some() {
                    return Ok(());
                }
                if self.slots[i].as_ref().is_some_and(|s| s.eps[ep].waiting) {
                    self.transfer(hc, i as u8 + 1, ep as u8)?;
                }
            }
        }
        Ok(())
    }
}
fn port_index(port: u8) -> Result<usize> {
    if !(1..=14).contains(&port) {
        return Err(fault("invalid port"));
    }
    Ok(usize::from(port - 1))
}
impl XhciController {
    /// The machine clocks microframes only while USBCMD.RS is set.
    pub fn running(&self) -> Result<bool> {
        Ok(self.lock()?.visible.cmd & 1 != 0)
    }
    pub fn set_run_changed(&self, wake: Arc<dyn Fn() + Send + Sync>) -> Result<()> {
        self.lock()?.run_changed = Some(wake);
        Ok(())
    }
    pub fn new(mem: Arc<dyn GuestMemory>, irq: Arc<dyn IrqSink>, gsi: u32) -> Self {
        Self {
            state: Mutex::new(Shared {
                engine: Some(Box::default()),
                ..Shared::default()
            }),
            reset_pending: AtomicBool::new(false),
            keyboard_ports: AtomicU16::new(0),
            conditional_intr_mapping: false,
            idle: Condvar::new(),
            mem,
            irq,
            gsi,
        }
    }
    /// Route nonzero targets to the primary event ring while using INTx.
    pub fn with_conditional_intr_mapping(mut self, enabled: bool) -> Self {
        self.conditional_intr_mapping = enabled;
        self
    }
    pub(super) fn lock(&self) -> Result<MutexGuard<'_, Shared>> {
        self.state.lock().map_err(|_| fault("state lock poisoned"))
    }
    pub(super) fn check_reset(&self) -> Result<()> {
        if self.reset_pending.load(Ordering::Acquire) {
            Err(fault("reset pending"))
        } else {
            Ok(())
        }
    }
    fn finish_owner(
        &self,
        mut engine: Box<Engine>,
        mut frame: u32,
        mut running: u32,
        mut result: Result<()>,
    ) -> Result<()> {
        struct PanicCleanup<'a>(&'a XhciController, bool);
        impl Drop for PanicCleanup<'_> {
            fn drop(&mut self) {
                if !self.1 {
                    let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
                    state.owner = None;
                    state.queue.clear();
                    self.0.idle.notify_all();
                }
            }
        }
        let mut cleanup = PanicCleanup(self, false);
        loop {
            if frame == engine.regs.mf && engine.regs.cmd & 1 != 0 {
                engine.flush_unclocked();
            }
            frame = engine.regs.mf;
            let mut state = self.lock()?;
            if !self.reset_pending.load(Ordering::Acquire) {
                state.visible = engine.regs;
                let changed = running != engine.regs.cmd & 1;
                running = engine.regs.cmd & 1;
                let wake = if changed {
                    state.run_changed.clone()
                } else {
                    None
                };
                drop(state);
                if let Some(wake) = wake {
                    wake();
                }
                result = result.and(engine.irqs(self));
                state = self.lock()?;
            }
            state.visible = engine.regs;
            if self.reset_pending.swap(false, Ordering::AcqRel) {
                state.visible.sts |= 0x801;
            }
            let Some(next) = state.queue.pop_front() else {
                state.owner = None;
                state.engine = Some(engine);
                cleanup.1 = true;
                self.idle.notify_all();
                return result;
            };
            drop(state);
            // Drain later work even after a failed operation. Report the first
            // failure to the owner rather than silently discarding it.
            result = result.and(next(self, &mut engine));
        }
    }
    // The owner may be inside a guest-memory, backend or IRQ callback. Writers
    // must be able to return before that callback finishes (including on the
    // same thread). Enqueue and release ownership under the same mutex.
    fn run(
        &self,
        reset: bool,
        op: impl FnOnce(&Self, &mut Engine) -> Result<()> + Send + 'static,
    ) -> Result<()> {
        let mut state = self.lock()?;
        if state.frozen {
            return Err(fault("quiesced"));
        }
        let Some(mut engine) = state.engine.take() else {
            state
                .queue
                .try_reserve(1)
                .map_err(|_| fault("work queue allocation failed"))?;
            state.queue.push_back(Box::new(op));
            if reset {
                self.reset_pending.store(true, Ordering::Release);
                state.visible.sts |= 0x801;
            }
            return Ok(());
        };
        state.owner = Some(thread::current().id());
        drop(state);
        let frame = engine.regs.mf;
        let running = engine.regs.cmd & 1;
        let result = op(self, &mut engine);
        self.finish_owner(engine, frame, running, result)
    }
    // Isolate HID input errors (e.g. full report queue) from any concurrent controller owner
    // such as a peripheral polling thread. When idle, return input errors directly to the
    // caller; when busy, enqueue non-blocking and drop rejected presses without failing the owner.
    fn run_input(
        &self,
        op: impl FnOnce(&Self, &mut Engine) -> (Result<()>, Result<()>) + Send + 'static,
    ) -> Result<()> {
        let mut state = self.lock()?;
        if state.frozen {
            return Err(fault("quiesced"));
        }
        let Some(mut engine) = state.engine.take() else {
            state
                .queue
                .try_reserve(1)
                .map_err(|_| fault("work queue allocation failed"))?;
            state.queue.push_back(Box::new(move |hc, s| op(hc, s).1));
            return Ok(());
        };
        state.owner = Some(thread::current().id());
        drop(state);
        let frame = engine.regs.mf;
        let running = engine.regs.cmd & 1;
        let (input_res, ctrl_res) = op(self, &mut engine);
        let owner_res = self.finish_owner(engine, frame, running, ctrl_res);
        input_res.and(owner_res)
    }
    pub(super) fn drained(&self) -> Result<MutexGuard<'_, Shared>> {
        let state = self.lock()?;
        if state.owner == Some(thread::current().id()) {
            return Err(fault("cannot quiesce from controller callback"));
        }
        self.idle
            .wait_while(state, |s| s.owner.is_some())
            .map_err(|_| fault("state lock poisoned"))
    }
    pub fn pci_config(&self) -> Result<XhciPciConfig> {
        Ok(self.lock()?.visible.pci)
    }
    pub fn config_read(&self, offset: u16, size: u8) -> Result<u32> {
        self.pci_config()?.config_read(offset, size)
    }
    pub fn config_write(&self, offset: u16, size: u8, value: u32) -> Result<()> {
        self.run(false, move |hc, s| {
            let was_master = s.regs.pci.bus_master_enabled();
            s.regs.pci.write(offset, size, value)?;
            if !was_master && s.regs.pci.bus_master_enabled() && s.blocked.is_some() {
                s.resume_events(hc)?;
            }
            Ok(())
        })
    }
    fn attach(&self, port: u8, mut device: Device) -> Result<()> {
        let p = port_index(port)?;
        let is_keyboard = matches!(device, Device::Keyboard(_));
        self.run(false, move |hc, s| {
            let speed = device.backend().speed() as u32;
            if (speed == 4) != (p < 7)
                || s.devices[p % 7].is_some()
                || s.devices[p % 7 + 7].is_some()
            {
                return Err(fault("speed mismatch or occupied connector"));
            }
            device
                .backend()
                .hotplug()
                .map_err(|_| fault("hotplug failed"))?;
            s.devices[p] = Some(device);
            if is_keyboard {
                hc.keyboard_ports.fetch_or(1u16 << p, Ordering::Release);
            }
            s.regs.attached(p, speed);
            s.change(hc, p, CSC)
        })
    }
    pub fn has_keyboard(&self, port: u8) -> Result<bool> {
        let p = port_index(port)?;
        Ok(self.keyboard_ports.load(Ordering::Acquire) & (1u16 << p) != 0)
    }
    pub fn attach_keyboard(&self, port: u8) -> Result<()> {
        self.attach(port, Device::Keyboard(UsbKeyboard::default()))
    }
    pub fn attach_tablet(&self, port: u8) -> Result<()> {
        self.attach(port, Device::Tablet(UsbTablet::default()))
    }
    pub fn attach_audio(&self, port: u8, audio: super::UsbAudioDevice) -> Result<()> {
        self.attach(port, Device::Audio(audio))
    }
    pub fn attach_apple_trackpad(&self, port: u8) -> Result<()> {
        self.attach(port, Device::Trackpad(super::UsbTrackpad::apple_mt2()))
    }
    pub fn attach_trackpad(&self, port: u8) -> Result<()> {
        self.attach(port, Device::Trackpad(super::UsbTrackpad::default()))
    }
    pub fn touch(&self, port: u8, contacts: &[super::TouchContact], click: bool) -> Result<()> {
        let p = port_index(port)?;
        if contacts.len() > 5 {
            return Err(fault("too many contacts"));
        }
        let contacts = contacts.to_vec();
        self.run_input(move |hc, s| {
            let Some(Device::Trackpad(t)) = &mut s.devices[p] else {
                return (Err(fault("no trackpad")), Ok(()));
            };
            if t.touch(&contacts, click).is_err() {
                return (Err(fault("trackpad input rejected")), Ok(()));
            }
            (Ok(()), s.retry(hc, p))
        })
    }
    pub fn attach_bluetooth(&self, port: u8, device: crate::wireless::UsbReimsBt) -> Result<()> {
        self.attach(port, Device::Bluetooth(device))
    }
    pub fn attach_backend(&self, port: u8, device: Box<dyn UsbDeviceBackend>) -> Result<()> {
        self.attach(port, Device::Host(device))
    }
    pub fn unplug(&self, port: u8) -> Result<()> {
        let p = port_index(port)?;
        self.run(false, move |hc, s| {
            let backend = s.devices[p]
                .as_mut()
                .ok_or_else(|| fault("empty port"))?
                .backend();
            backend
                .cancel(None)
                .and_then(|()| backend.unplug())
                .map_err(|_| fault("unplug failed"))?;
            s.devices[p] = None;
            s.reset_remaining[p] = 0;
            hc.keyboard_ports.fetch_and(!(1u16 << p), Ordering::Release);
            s.regs.ports[p] = [EMPTY, 0];
            for slot in s
                .slots
                .iter_mut()
                .flatten()
                .filter(|slot| slot.port == port)
            {
                slot.disconnected = true;
            }
            s.change(hc, p, CSC)
        })
    }
    pub fn key(&self, port: u8, usage: u8, pressed: bool) -> Result<()> {
        let p = port_index(port)?;
        self.run_input(move |hc, s| {
            let Some(Device::Keyboard(k)) = &mut s.devices[p] else {
                return (Err(fault("no keyboard")), Ok(()));
            };
            if k.key(usage, pressed).is_err() {
                return (Err(fault("keyboard input rejected")), Ok(()));
            }
            (Ok(()), s.retry(hc, p))
        })
    }
    pub fn leds(&self, port: u8) -> Result<u8> {
        let p = port_index(port)?;
        let shared = self.lock()?;
        match shared.engine.as_ref().and_then(|s| s.devices[p].as_ref()) {
            Some(Device::Keyboard(k)) => Ok(k.leds()),
            _ => Err(fault("keyboard unavailable")),
        }
    }
    pub fn pointer(&self, port: u8, buttons: u8, x: u16, y: u16, wheel: i8) -> Result<()> {
        let p = port_index(port)?;
        self.run_input(move |hc, s| {
            let Some(Device::Tablet(t)) = &mut s.devices[p] else {
                return (Err(fault("no tablet")), Ok(()));
            };
            if t.pointer(buttons, x, y, wheel).is_err() {
                return (Err(fault("tablet input rejected")), Ok(()));
            }
            (Ok(()), s.retry(hc, p))
        })
    }
    pub fn wake(&self, port: u8) -> Result<()> {
        let p = port_index(port)?;
        self.run(false, move |hc, s| {
            s.resume_commands(hc)?;
            s.retry(hc, p)
        })
    }
    pub fn advance_microframes(&self, frames: u32) -> Result<()> {
        self.run(false, move |hc, s| {
            if frames == 0 || s.regs.cmd & 1 == 0 {
                return Ok(());
            }
            s.regs.mf = s.regs.mf.wrapping_add(frames) & 0x3fff;
            for i in &mut s.regs.intrs {
                i.imod = (i.imod & 0xffff)
                    | ((i.imod >> 16).saturating_sub(frames.saturating_mul(500)) << 16);
                if i.update() {
                    s.regs.sts |= 8
                }
            }
            s.resume_commands(hc)?;
            for p in 0..14 {
                if s.reset_remaining[p] > 0 {
                    s.reset_remaining[p] = s.reset_remaining[p].saturating_sub(frames);
                    if s.reset_remaining[p] == 0 {
                        s.regs.ports[p][0] = (s.regs.ports[p][0] & !(0x1e0 | PR)) | 2;
                        s.change(hc, p, PRC)?;
                    }
                    continue;
                }
                if let Some(device) = &mut s.devices[p] {
                    device.advance(frames);
                    // Poll each waiting endpoint once per tick, including
                    // adapters without a device-local clock.
                    s.retry(hc, p)?;
                }
            }
            Ok(())
        })
    }
}
fn access(offset: u64, n: usize) -> bool {
    offset < XHCI_BAR0_SIZE
        && matches!(n, 1 | 2 | 4 | 8)
        && offset.is_multiple_of(n as u64)
        && (n >= 4 || offset < USBCMD)
}
impl MmioHandler for XhciController {
    fn mmio_read(&self, o: u64, data: &mut [u8]) -> Bus {
        let Ok(shared) = self.lock() else {
            return Bus::Fault;
        };
        if !shared.visible.pci.mem_space_enabled() || o >= XHCI_BAR0_SIZE {
            return Bus::Unmapped;
        }
        if !access(o, data.len()) {
            return Bus::Fault;
        }
        for (i, b) in data.iter_mut().enumerate() {
            let addr = o + i as u64;
            *b = (shared.visible.read(addr & !3) >> (8 * (addr & 3))) as u8;
        }
        Bus::Handled
    }
    fn mmio_write(&self, o: u64, data: &[u8]) -> Bus {
        let Ok(pci) = self.pci_config() else {
            return Bus::Fault;
        };
        if !pci.mem_space_enabled() || o >= XHCI_BAR0_SIZE {
            return Bus::Unmapped;
        }
        if !access(o, data.len()) || data.len() < 4 {
            return Bus::Fault;
        }
        let reset = o == USBCMD && data[0] & 2 != 0;
        let mut value = [0; 8];
        let len = data.len();
        value[..len].copy_from_slice(data);
        match self.run(reset, move |hc, s| {
            let blocked = s
                .blocked
                .map(|n| (n, s.regs.intrs[usize::from(n)].erdp & !15));
            for (i, chunk) in value[..len].as_chunks::<4>().0.iter().enumerate() {
                let v = u32::from_le_bytes(*chunk);
                s.write(hc, o + i as u64 * 4, v)?;
            }
            if let Some((n, old)) = blocked
                && s.blocked == Some(n)
                && (s.regs.intrs[usize::from(n)].erdp & !15 != old
                    || o == USBCMD && value[0] & 1 != 0)
            {
                s.resume_events(hc)?;
            }
            Ok(())
        }) {
            Ok(()) => Bus::Handled,
            Err(_) => Bus::Fault,
        }
    }
}
