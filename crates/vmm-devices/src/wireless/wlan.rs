use super::{
    AwdlCapabilities, BAR_SIZE, Result, Side, WlanBackend, WlanPciConfig, fault,
    ring::{self, Rings},
    wire::*,
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender},
    },
    thread::{self, JoinHandle},
};
use vmm_contracts::{BusAccessResult as Bus, GuestMemory, IrqSink, MmioHandler, VmmError};

#[derive(Default)]
pub(super) struct Channel {
    pub config: u64,
    pub status: u32,
    pub rings: Option<Rings>,
    pub epoch: u64,
    pub scheduled: Option<u64>,
}
impl Channel {
    pub fn schedule(&mut self) {
        if self.status == RUNNING {
            self.scheduled = Some(self.epoch)
        }
    }
}
pub(super) const SIDES: [Side; 2] = [Side::Wifi, Side::Awdl];
pub(super) struct Engine {
    pub pci: WlanPciConfig,
    pub mem: Arc<dyn GuestMemory>,
    pub irq: Arc<dyn IrqSink>,
    pub backend: Arc<dyn WlanBackend>,
    pub mac: [u8; 6],
    pub caps: Option<AwdlCapabilities>,
    pub channels: [Channel; 2],
    pub driver: u32,
    pub link: bool,
    pub frozen: bool,
    error: Option<VmmError>,
    detached: Arc<AtomicBool>,
}
impl Engine {
    fn active(&self) -> Result<()> {
        if self.frozen {
            Err(fault("WLAN quiesced"))
        } else {
            Ok(())
        }
    }
    fn stop(&mut self, i: usize) -> Result<()> {
        let c = &mut self.channels[i];
        c.epoch = c.epoch.wrapping_add(1);
        c.scheduled = None;
        c.status = STOPPED;
        self.pci.pending &= !(1 << i);
        let linked = i == 0 && self.link;
        if linked {
            self.link = false
        }
        let stopped = if c.rings.take().is_some() {
            self.backend.stop(SIDES[i])
        } else {
            Ok(())
        };
        if linked {
            stopped.and(self.backend.link(false))
        } else {
            stopped
        }
    }
    fn refuse(&mut self, i: usize, why: VmmError) -> Result<()> {
        let result = self.stop(i);
        self.channels[i].status = REFUSED;
        self.pci.pending |= 1 << i;
        self.error = Some(why);
        if self.detached.load(Ordering::Acquire) {
            return result;
        }
        result.and(self.pci.deliver(self.irq.as_ref()))
    }
    fn control(&mut self, i: usize, v: u32) -> Result<()> {
        if v > 1 || i == 1 && self.caps.is_none() {
            return Ok(());
        }
        self.stop(i)?;
        if v == 0 {
            return Ok(());
        }
        if !self.pci.bus_master_enabled() {
            return self.refuse(i, fault("bus mastering disabled"));
        }
        let rings = match ring::start(self.mem.as_ref(), self.channels[i].config, SIDES[i]) {
            Ok(r) => r,
            Err(e) => return self.refuse(i, e),
        };
        if let Err(e) = self.backend.start(SIDES[i]) {
            return self.refuse(i, e);
        }
        let c = &mut self.channels[i];
        c.rings = Some(rings);
        c.status = RUNNING;
        c.schedule();
        Ok(())
    }
    fn service(&mut self, i: usize) -> Result<()> {
        let c = &mut self.channels[i];
        if self.detached.load(Ordering::Acquire)
            || self.frozen
            || c.scheduled.take() != Some(c.epoch)
        {
            return Ok(());
        }
        let Some(rings) = &mut c.rings else {
            return Ok(());
        };
        let pass = ring::service(
            rings,
            self.mem.as_ref(),
            self.backend.as_ref(),
            SIDES[i],
            &self.detached,
        );
        if self.detached.load(Ordering::Acquire) {
            return Ok(());
        }
        match pass {
            Ok((again, interrupt)) => {
                if again {
                    c.schedule()
                }
                if interrupt {
                    self.pci.pending |= 1 << i;
                }
                self.pci.deliver(self.irq.as_ref())
            }
            Err(e) => self.refuse(i, e),
        }
    }
    fn read(&self, o: u64) -> u32 {
        let mut mac = [0; 8];
        mac[..6].copy_from_slice(&self.mac);
        let mac = u64::from_le_bytes(mac);
        match o {
            0 => MAGIC,
            4 => VERSION,
            8 => mac as u32,
            12 => (mac >> 32) as u32,
            0x10 => self.channels[0].status,
            0x14 => self.channels[0].config as u32,
            0x18 => (self.channels[0].config >> 32) as u32,
            0x28 => self.caps.is_some() as u32,
            0x40 => self.channels[1].config as u32,
            0x44 => (self.channels[1].config >> 32) as u32,
            0x4c => self.channels[1].status,
            0x54 => self.caps.map_or(0, |a| a.channels),
            0x58..=0x7c => {
                let mut all = [0; 40];
                if let Some(caps) = self.caps {
                    all[..26].copy_from_slice(&caps.ht);
                    all[28..].copy_from_slice(&caps.vht)
                }
                u32::from_le_bytes(all.as_chunks::<4>().0[(o as usize - 0x58) / 4])
            }
            0x80 => self.driver,
            0x1000..=0x100c => self.pci.table[(o as usize - 0x1000) / 4],
            0x1800 => (self.pci.pending != 0) as u32,
            _ => 0,
        }
    }
    fn write(&mut self, o: u64, v: u32) -> Result<()> {
        self.active()?;
        let i = usize::from(o >= 0x40);
        match o {
            0x14 | 0x40 => {
                self.channels[i].config = (self.channels[i].config & !0xffff_ffff) | u64::from(v)
            }
            0x18 | 0x44 => {
                self.channels[i].config =
                    (self.channels[i].config & 0xffff_ffff) | (u64::from(v) << 32)
            }
            0x1c | 0x48 => return self.control(i, v),
            0x20 | 0x50 => self.channels[i].schedule(),
            0x24 if self.channels[0].status == RUNNING => {
                self.backend.link(v == 1)?;
                self.link = v == 1
            }
            0x80 if v != 0 && self.driver == 0 => {
                self.backend.driver(v)?;
                self.driver = v
            }
            0x1000..=0x100c => {
                self.pci.table[(o as usize - 0x1000) / 4] = if o == 0x100c { v & 1 } else { v };
                return self.pci.deliver(self.irq.as_ref());
            }
            _ => {}
        }
        Ok(())
    }
    fn shutdown(&mut self) -> Result<()> {
        self.stop(0).and(self.stop(1))
    }
}

type Work = Box<dyn FnOnce(&mut Engine) + Send>;
/// The worker owns all pins, backend calls, DMA and MSI-X delivery. Each
/// synchronous command is a barrier against all previous worker callbacks.
pub struct ReimsWlan {
    tx: Option<SyncSender<Work>>,
    detached: Arc<AtomicBool>,
    worker: Option<JoinHandle<Result<()>>>,
}
fn disconnected() -> VmmError {
    fault("WLAN worker unavailable")
}
impl ReimsWlan {
    pub fn new(
        mem: Arc<dyn GuestMemory>,
        irq: Arc<dyn IrqSink>,
        backend: Arc<dyn WlanBackend>,
        mac: [u8; 6],
    ) -> Result<Self> {
        let caps = backend.awdl_capabilities();
        let detached = Arc::new(AtomicBool::new(false));
        let mut engine = Engine {
            mem,
            irq,
            backend,
            mac,
            caps,
            pci: WlanPciConfig::default(),
            channels: Default::default(),
            driver: 0,
            link: false,
            frozen: false,
            error: None,
            detached: detached.clone(),
        };
        let (tx, rx) = mpsc::sync_channel::<Work>(32);
        let worker = thread::Builder::new()
            .name("reims-wlan".into())
            .spawn(move || {
                loop {
                    let again =
                        !engine.frozen && engine.channels.iter().any(|s| s.scheduled.is_some());
                    if again {
                        match rx.try_recv() {
                            Ok(work) => work(&mut engine),
                            Err(mpsc::TryRecvError::Disconnected) => break,
                            Err(mpsc::TryRecvError::Empty) => {}
                        }
                    } else if let Ok(work) = rx.recv() {
                        work(&mut engine)
                    } else {
                        break;
                    }
                    for i in 0..2 {
                        if let Err(e) = engine.service(i) {
                            engine.error = Some(e)
                        }
                    }
                }
                engine.shutdown()
            })
            .map_err(|e| fault(&e.to_string()))?;
        Ok(Self {
            tx: Some(tx),
            detached,
            worker: Some(worker),
        })
    }
    pub(super) fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Engine) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        if self
            .worker
            .as_ref()
            .is_some_and(|h| h.thread().id() == thread::current().id())
        {
            return Err(fault("reentrant WLAN command"));
        }
        let (tx, rx) = mpsc::sync_channel(1);
        self.tx
            .as_ref()
            .ok_or_else(disconnected)?
            .send(Box::new(move |e| {
                let result = f(e);
                if tx.send(result).is_err() {
                    e.error = Some(disconnected())
                }
            }))
            .map_err(|_| disconnected())?;
        rx.recv().map_err(|_| disconnected())?
    }
    pub fn wake(&self, side: Side) -> Result<()> {
        self.run(move |e| {
            e.active()?;
            e.channels[side as usize].schedule();
            Ok(())
        })
    }
    pub fn take_error(&self) -> Result<Option<VmmError>> {
        self.run(|e| Ok(e.error.take()))
    }
    pub fn reset(&self) -> Result<()> {
        self.run(|e| {
            e.active()?;
            let result = e.shutdown();
            e.pci = Default::default();
            e.driver = 0;
            e.error = None;
            for c in &mut e.channels {
                c.config = 0
            }
            result.and(e.backend.reset())
        })
    }
    pub fn pci_config(&self) -> Result<WlanPciConfig> {
        self.run(|e| Ok(e.pci))
    }
    pub fn config_read(&self, o: u16, size: u8) -> Result<u32> {
        self.pci_config()?.config_read(o, size)
    }
    pub fn config_write(&self, o: u16, size: u8, v: u32) -> Result<()> {
        self.run(move |e| {
            e.active()?;
            let master = e.pci.bus_master_enabled();
            e.pci.write(o, size, v)?;
            if master && !e.pci.bus_master_enabled() {
                e.shutdown()?
            }
            e.pci.deliver(e.irq.as_ref())
        })
    }
}
impl Drop for ReimsWlan {
    fn drop(&mut self) {
        drop(self.tx.take());
        if let Some(worker) = self.worker.take() {
            if worker.thread().id() == thread::current().id() {
                // An adapter may release the final strong handle in a callback.
                // Self-join is impossible. Invalidate this pass before returning.
                self.detached.store(true, Ordering::Release);
                return;
            }
            match worker.join() {
                Ok(Ok(())) => {}
                Ok(Err(e)) => eprintln!("WLAN shutdown failed: {e}"),
                Err(_) => eprintln!("WLAN worker terminated abnormally"),
            }
        }
    }
}
fn access(e: &Engine, o: u64, len: usize) -> Bus {
    if o >= BAR_SIZE || !e.pci.mem_space_enabled() {
        Bus::Unmapped
    } else if !o.is_multiple_of(4) || len != 4 {
        Bus::Fault
    } else {
        Bus::Handled
    }
}
impl MmioHandler for ReimsWlan {
    fn mmio_read(&self, o: u64, data: &mut [u8]) -> Bus {
        let len = data.len();
        match self.run(move |e| Ok((access(e, o, len), e.read(o)))) {
            Ok((Bus::Handled, v)) => {
                data.copy_from_slice(&v.to_le_bytes());
                Bus::Handled
            }
            Ok((status, _)) => status,
            Err(_) => Bus::Fault,
        }
    }
    fn mmio_write(&self, o: u64, data: &[u8]) -> Bus {
        let Ok(raw) = data.try_into() else {
            return Bus::Fault;
        };
        let v = u32::from_le_bytes(raw);
        self.run(move |e| {
            let status = access(e, o, 4);
            if status == Bus::Handled {
                e.write(o, v)?
            }
            Ok(status)
        })
        .unwrap_or(Bus::Fault)
    }
}
