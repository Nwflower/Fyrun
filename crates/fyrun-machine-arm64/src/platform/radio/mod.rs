//! A peer is shared by xHCI Bluetooth and RWLN. IPC callbacks only wake
//! the worker. Its gate excludes DMA retries during the entire rollback window.
mod fence;
pub(super) use fence::{Fence, FencedWlan};

use super::{UsbPorts, pcie::PciHost};
use fyrun_devices::{
    PciSlot,
    usb::XhciController,
    wireless::{ReimsWlan, Side, UsbReimsBt},
};
use fyrun_host::wireless::{Queue, WirelessBusPeer};
use fyrun_types::{BusAccessResult, GuestMemory, IrqSink, MmioHandler, VmmError};
use std::{
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

type Result<T> = std::result::Result<T, VmmError>;
fn device(reason: impl ToString) -> VmmError {
    VmmError::Device(format!("vmapple wireless: {}", reason.to_string()))
}
const SLOT: u8 = PciSlot::ReimsWlan as u8;

#[derive(Default)]
struct Signal {
    ready: AtomicU8,
    stop: AtomicBool,
    gate: Mutex<Option<VmmError>>,
}

struct Service {
    wlan: Arc<ReimsWlan>,
    usb: Arc<XhciController>,
    irq: Arc<dyn IrqSink>,
    gsi: u32,
    signal: Arc<Signal>,
}
impl Service {
    fn poll(&self) -> Result<()> {
        let mask = self.signal.ready.swap(0, Ordering::AcqRel);
        if mask & 1 != 0 {
            self.usb.wake(UsbPorts::BLUETOOTH)?;
        }
        if mask & 2 != 0 {
            self.wlan.wake(Side::Awdl)?;
        }
        // RWLN internally signals MSI-X only. Mirror the PBA on INTA
        // while memory decoding is enabled and INTx is not disabled.
        let pci = self.wlan.pci_config()?;
        let legacy = !pci.msix_enabled() && pci.config_read(4, 2)? & 0x402 == 2;
        let mut bits = [0; 4];
        if legacy && self.wlan.mmio_read(0x1800, &mut bits) == BusAccessResult::Fault {
            return Err(device("PBA read failed"));
        }
        self.irq.set_gsi_level(self.gsi, legacy && bits[0] != 0)
    }
    fn run(self) {
        loop {
            thread::park_timeout(Duration::from_millis(5));
            let mut failure = match self.signal.gate.lock() {
                Ok(lock) => lock,
                Err(e) => {
                    eprintln!("wireless worker: {e}");
                    return;
                }
            };
            if self.signal.stop.load(Ordering::Acquire) {
                return;
            }
            if let Err(e) = self.poll() {
                *failure = Some(e);
                return;
            }
        }
    }
}

pub(super) struct Radio {
    pub peer: Arc<WirelessBusPeer>,
    pub codec: Arc<FencedWlan>,
    signal: Arc<Signal>,
    worker: Option<JoinHandle<()>>,
}
impl Radio {
    pub fn attach(
        peer: WirelessBusPeer,
        pci: &PciHost,
        memory: Arc<dyn GuestMemory>,
        usb: &Arc<XhciController>,
    ) -> Result<(Arc<ReimsWlan>, Self)> {
        let peer = Arc::new(peer);
        let irq = pci.intx_sink(SLOT);
        let backend = fyrun_devices::wireless::HostWlanAdapter::new(peer.clone(), None)?;
        let wlan = Arc::new(ReimsWlan::new(
            memory,
            irq.clone(),
            Arc::new(backend),
            peer.address(),
        )?);
        let bt = UsbReimsBt::new(Arc::new(fyrun_devices::wireless::HostBtAdapter::new(
            peer.clone(),
        )));
        usb.attach_bluetooth(UsbPorts::BLUETOOTH, bt)?;
        let signal = Arc::new(Signal::default());
        let service = Service {
            gsi: pci.intx_gsi(SLOT, 0),
            wlan: wlan.clone(),
            usb: usb.clone(),
            irq,
            signal: signal.clone(),
        };
        let worker = thread::Builder::new()
            .name("arm64-radio".into())
            .spawn(move || service.run())
            .map_err(device)?;
        let handle = worker.thread().clone();
        let radio = Self {
            peer,
            codec: Arc::new(FencedWlan::new(wlan.clone())),
            signal: signal.clone(),
            worker: Some(worker),
        };
        radio.peer.set_wake(Some(Arc::new(move |q| {
            signal
                .ready
                .fetch_or(if q == Queue::Bluetooth { 1 } else { 2 }, Ordering::Release);
            handle.unpark();
        })))?;
        Ok((wlan, radio))
    }
    pub fn pause(&self) -> Result<MutexGuard<'_, Option<VmmError>>> {
        let lock = self
            .signal
            .gate
            .lock()
            .map_err(|_| device("worker gate poisoned"))?;
        if let Some(err) = lock.as_ref() {
            return Err(err.clone());
        }
        self.peer.stats()?;
        Ok(lock)
    }
}
impl Drop for Radio {
    fn drop(&mut self) {
        self.signal.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            if worker.join().is_err() {
                eprintln!("wireless worker panicked");
            }
        }
        if let Err(e) = self.peer.set_wake(None) {
            eprintln!("wireless callback: {e}");
        }
        // Dropping the machine must retire its identity even if a console
        // retains an Arc to either controller.
        if let Err(e) = self.codec.wlan.reset() {
            eprintln!("wireless reset: {e}");
        }
        if let Err(e) = self.peer.shutdown() {
            eprintln!("wireless shutdown: {e}");
        }
    }
}
