//! Optional Q35 radio pair. Only the wake worker may turn IPC readiness into DMA.

use crate::{
    Machine, Result, device, invalid, lock, pci::endpoint_state::Model, vcpu_loop::Control,
    vmstate::state as vm_state,
};
pub type HostBtAdapter = fyrun_devices::wireless::HostBtAdapter<WirelessBusPeer>;
use fyrun_devices::{
    PciSlot,
    usb::XhciController,
    wireless::{ReimsWlan, Side, UsbReimsBt},
};
use fyrun_host::{
    net::HostNet,
    wireless::{Queue, WirelessBusPeer},
};
use fyrun_memory::GuestMemoryManager;
use fyrun_types::{
    AddressRangeKind, AddressSpacePlan, BusAccessResult, Gpa, GuestMemory, IrqSink, MemoryLayout,
    MmioHandler, PinnedGuestSlice,
};
use std::{
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};
pub type HostWlanAdapter = fyrun_devices::wireless::HostWlanAdapter<WirelessBusPeer>;

pub const BT_PORT: u8 = 10;

// RWL1 restore only pins ring control memory while frozen. Check geometry
// against the target topology and return private scratch, never a guest alias.
pub(crate) struct ProbeRam {
    plan: AddressSpacePlan,
    scratch: GuestMemoryManager,
}
impl ProbeRam {
    pub fn new(plan: AddressSpacePlan) -> Result<Self> {
        Ok(Self {
            plan,
            scratch: GuestMemoryManager::new_ram(MemoryLayout::macos_q35(), 128 * 1024)?,
        })
    }
}
impl GuestMemory for ProbeRam {
    fn ram_size(&self) -> u64 {
        self.plan
            .ranges
            .iter()
            .filter(|r| r.kind == AddressRangeKind::Ram)
            .map(|r| r.size)
            .sum()
    }
    fn read_gpa(&self, _: Gpa, _: &mut [u8]) -> Result<()> {
        Err(vm_state("preflight DMA read"))
    }
    fn write_gpa(&self, _: Gpa, _: &[u8]) -> Result<()> {
        Err(vm_state("preflight DMA write"))
    }
    fn load_u16_atomic(&self, _: Gpa) -> Result<u16> {
        Err(vm_state("preflight DMA load"))
    }
    fn store_u16_atomic(&self, _: Gpa, _: u16) -> Result<()> {
        Err(vm_state("preflight DMA store"))
    }
    fn pin_range(&self, p: Gpa, len: usize) -> Result<PinnedGuestSlice> {
        let end =
            p.0.checked_add(len as u64)
                .ok_or_else(|| vm_state("ring GPA overflow"))?;
        if !self
            .plan
            .ranges
            .iter()
            .any(|r| r.kind == AddressRangeKind::Ram && p.0 >= r.start && end <= r.start + r.size)
        {
            return Err(vm_state("RWLN ring outside RAM"));
        }
        self.scratch.pin_range(Gpa(0), len)
    }
}
#[derive(Default)]
struct Signal {
    pending: AtomicU8,
    stop: AtomicBool,
    gate: Mutex<()>,
}
struct Targets {
    hc: Arc<XhciController>,
    wlan: Arc<ReimsWlan>,
    irq: Arc<dyn IrqSink>,
    gsi: u32,
    host_net: bool,
}
impl Targets {
    fn service(&self, pending: u8) -> Result<()> {
        if pending & 1 != 0 {
            self.hc.wake(BT_PORT)?;
        }
        if pending & 2 != 0 {
            self.wlan.wake(Side::Awdl)?;
        }
        if self.host_net {
            self.wlan.wake(Side::Wifi)?;
        }
        // The native RWLN device only drives MSI-X. The Q35 bridge maps its
        // pending bit to INTA while legacy interrupts and memory are enabled.
        let pci = self.wlan.pci_config()?;
        let mut pba = [0; 4];
        let legacy = !pci.msix_enabled() && pci.config_read(4, 2)? & 0x402 == 2;
        if legacy && self.wlan.mmio_read(0x1800, &mut pba) == BusAccessResult::Fault {
            return Err(device("RWLN pending-bit read"));
        }
        self.irq.set_gsi_level(self.gsi, legacy && pba[0] != 0)
    }
}
pub(crate) struct Work {
    signal: Arc<Signal>,
    worker: Option<JoinHandle<()>>,
    wlan: Arc<ReimsWlan>,
    peer: Arc<WirelessBusPeer>,
    net: Option<HostNet>,
}
impl Work {
    fn start(
        targets: Targets,
        peer: Arc<WirelessBusPeer>,
        net: Option<HostNet>,
        control: Arc<Control>,
    ) -> Result<Self> {
        let signal = Arc::new(Signal::default());
        let s = signal.clone();
        let wlan = targets.wlan.clone();
        let worker = thread::Builder::new()
            .name("q35-rf-wake".into())
            .spawn(move || {
                while !s.stop.load(Ordering::Acquire) {
                    thread::park_timeout(Duration::from_millis(5));
                    let result = lock(&s.gate).and_then(|_guard| {
                        if s.stop.load(Ordering::Acquire) {
                            return Ok(());
                        }
                        targets.service(s.pending.swap(0, Ordering::AcqRel))
                    });
                    if let Err(e) = result {
                        control.fail(e);
                        break;
                    }
                }
            })
            .map_err(device)?;
        let handle = worker.thread().clone();
        let work = Self {
            signal: signal.clone(),
            worker: Some(worker),
            wlan,
            peer,
            net,
        };
        work.peer.set_wake(Some(Arc::new(move |queue| {
            let bit = if queue == Queue::Bluetooth { 1 } else { 2 };
            signal.pending.fetch_or(bit, Ordering::Release);
            handle.unpark();
        })))?;
        Ok(work)
    }
    pub fn stage(&self) -> Result<fyrun_host::wireless::Staged<'_>> {
        self.peer.stage()
    }
    pub fn pause(&self) -> Result<MutexGuard<'_, ()>> {
        lock(&self.signal.gate)
    }
    pub fn close(&mut self) -> Result<()> {
        let Some(worker) = self.worker.take() else {
            return Ok(());
        };
        self.signal.stop.store(true, Ordering::Release);
        worker.thread().unpark();
        let joined = worker
            .join()
            .map_err(|_| device("wireless wake worker panicked"));
        let callbacks = self.peer.set_wake(None);
        let reset = self.wlan.reset();
        let stopped = self.peer.shutdown();
        let net = self.net.as_ref().map_or(Ok(()), HostNet::shutdown);
        joined.and(callbacks).and(reset).and(stopped).and(net)
    }
}
impl Drop for Work {
    fn drop(&mut self) {
        if let Err(e) = self.close() {
            eprintln!("wireless teardown: {e}");
        }
    }
}

impl Machine {
    /// Install both devices. The peer's address must be a unique unicast MAC.
    /// An absent station backend selects bounded local Ethernet loopback.
    pub fn attach_wireless(
        &mut self,
        peer: WirelessBusPeer,
        station: Option<HostNet>,
    ) -> Result<Arc<ReimsWlan>> {
        self.idle()?;
        let slot = PciSlot::ReimsWlan;
        self.pci.ensure_free(slot)?;
        if self.bt_identity.get().is_some() {
            return Err(invalid("Bluetooth already attached"));
        }
        if self.gpu.is_some() {
            self.topology.validate_bars(true)?;
        }
        let id = peer.address();
        let peer = Arc::new(peer);
        let backend = Arc::new(HostWlanAdapter::new(peer.clone(), station.clone())?);
        let (gsi, irq) = self.pci_irq(slot, 0)?;
        let ctrl = Arc::new(ReimsWlan::new(self.dma_memory(), irq.clone(), backend, id)?);
        let hc = match &self.endpoints.xhci {
            Some(hc) => hc.clone(),
            None => self.attach_xhci()?,
        };
        let bt = UsbReimsBt::new(Arc::new(HostBtAdapter::new(peer.clone())));
        let model = Model::Wlan(id, station.is_some(), self.topology.plan().clone());
        let targets = Targets {
            wlan: ctrl.clone(),
            hc: hc.clone(),
            irq,
            gsi,
            host_net: station.is_some(),
        };
        let work = Work::start(targets, peer, station, self.control.clone())?;
        hc.attach_bluetooth(BT_PORT, bt)?;
        let wlan = match self.install_shared_endpoint(slot, gsi, ctrl, model) {
            Ok(ctrl) => ctrl,
            Err(e) => {
                hc.unplug(BT_PORT)?;
                return Err(e);
            }
        };
        self.bt_identity
            .set(id)
            .map_err(|_| invalid("Bluetooth identity changed"))?;
        self.wireless = Some(work);
        Ok(wlan)
    }
}
