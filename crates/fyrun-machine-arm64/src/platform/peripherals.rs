//! Optional PCI and USB backends. All GPA, interrupt and connector assignments
//! belong to the machine, never to a host transport.
use super::{devices::VirtioEndpoint, pcie::PciHost};
use fyrun_devices::{
    PciSlot,
    usb::{UsbDeviceBackend, UsbError, UsbResult, UsbSpeed, XhciController},
    virtio::{ConsoleBackend, LocalDirFsBackend, VirtioPci},
};
use fyrun_host::usb::{HostUsbError, HostUsbSpeed, HostUsbTransport};
use fyrun_types::{GuestMemory, VmmError};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

pub struct FsExport {
    pub backend: LocalDirFsBackend,
    pub tag: String,
    pub request_queues: u32,
}
pub struct ConsoleConfig {
    pub backend: Arc<dyn ConsoleBackend>,
    pub ports: u8,
    pub cols: u16,
    pub rows: u16,
}

pub(super) fn attach_fs(
    pci: &PciHost,
    mem: Arc<dyn GuestMemory>,
    fs: FsExport,
) -> Result<Arc<VirtioPci>, VmmError> {
    let slot = PciSlot::VirtioFs as u8;
    let dev = Arc::new(VirtioPci::fs(
        mem,
        pci.intx_sink(slot),
        pci.intx_gsi(slot, 0),
        fs.backend,
        &fs.tag,
        fs.request_queues,
        None,
    )?);
    pci.attach(slot, Box::new(VirtioEndpoint { dev: dev.clone() }))?;
    Ok(dev)
}
pub(super) fn attach_console(
    pci: &PciHost,
    mem: Arc<dyn GuestMemory>,
    console: ConsoleConfig,
) -> Result<Arc<VirtioPci>, VmmError> {
    let slot = PciSlot::VirtioConsole as u8;
    let dev = Arc::new(VirtioPci::console(
        mem,
        pci.intx_sink(slot),
        pci.intx_gsi(slot, 0),
        console.backend,
        console.ports,
        console.cols,
        console.rows,
    )?);
    pci.attach(slot, Box::new(VirtioEndpoint { dev: dev.clone() }))?;
    Ok(dev)
}

pub struct UsbPorts;
impl UsbPorts {
    pub const AUDIO: u8 = 8;
    pub const TRACKPAD: u8 = 9;
    pub const BLUETOOTH: u8 = 10;
    pub const HOST: u8 = 11;
    pub const KEYBOARD: u8 = 12;
    pub const HOST_SUPER: u8 = 4;
}

pub(super) struct HostPort {
    number: u8,
    disconnected: Arc<AtomicBool>,
}
impl HostPort {
    pub fn attach(hc: &XhciController, host: Box<dyn HostUsbTransport>) -> Result<Self, VmmError> {
        let number = if host.speed() == HostUsbSpeed::Super {
            UsbPorts::HOST_SUPER
        } else {
            UsbPorts::HOST
        };
        let disconnected = Arc::new(AtomicBool::new(false));
        hc.attach_backend(
            number,
            Box::new(Transport {
                host,
                disconnected: disconnected.clone(),
            }),
        )?;
        Ok(Self {
            number,
            disconnected,
        })
    }
    pub fn poll(&self, hc: &XhciController) -> Result<(), VmmError> {
        if self.disconnected.load(Ordering::Acquire) {
            hc.unplug(self.number)?;
            self.disconnected.store(false, Ordering::Release);
            Ok(())
        } else {
            hc.wake(self.number)
        }
    }
}

struct Transport {
    host: Box<dyn HostUsbTransport>,
    disconnected: Arc<AtomicBool>,
}
impl Transport {
    fn error(&self, e: HostUsbError) -> UsbError {
        match e {
            HostUsbError::Nak => UsbError::Nak,
            HostUsbError::Stall => UsbError::Stall,
            HostUsbError::Babble => UsbError::Babble,
            HostUsbError::Transaction => UsbError::Transaction,
            other => {
                if other == HostUsbError::Disconnected {
                    self.disconnected.store(true, Ordering::Release);
                }
                eprintln!("ARM64 USB transport: {other}");
                UsbError::Transaction
            }
        }
    }
    fn teardown(&self, e: HostUsbError) -> UsbResult<()> {
        if e == HostUsbError::Disconnected {
            // The external endpoint has already gone away.
            eprintln!("ARM64 USB teardown: {e}");
            Ok(())
        } else {
            Err(self.error(e))
        }
    }
}
impl UsbDeviceBackend for Transport {
    fn speed(&self) -> UsbSpeed {
        match self.host.speed() {
            HostUsbSpeed::Full => UsbSpeed::Full,
            HostUsbSpeed::Low => UsbSpeed::Low,
            HostUsbSpeed::High => UsbSpeed::High,
            HostUsbSpeed::Super => UsbSpeed::Super,
        }
    }
    fn hotplug(&mut self) -> UsbResult<()> {
        self.host.hotplug().map_err(|e| self.error(e))
    }
    fn unplug(&mut self) -> UsbResult<()> {
        self.host.unplug().or_else(|e| self.teardown(e))
    }
    fn reset(&mut self) -> UsbResult<()> {
        self.host.reset().map_err(|e| self.error(e))
    }
    fn cancel(&mut self, ep: Option<u8>) -> UsbResult<()> {
        self.host.cancel(ep).or_else(|e| {
            if ep.is_none() {
                self.teardown(e)
            } else {
                Err(self.error(e))
            }
        })
    }
    fn control(&mut self, setup: [u8; 8], data: &mut [u8]) -> UsbResult<usize> {
        self.host.control(setup, data).map_err(|e| self.error(e))
    }
    fn bulk(&mut self, ep: u8, data: &mut [u8]) -> UsbResult<usize> {
        self.host.bulk(ep, data).map_err(|e| self.error(e))
    }
    fn interrupt(&mut self, ep: u8, data: &mut [u8]) -> UsbResult<usize> {
        self.host.interrupt(ep, data).map_err(|e| self.error(e))
    }
    fn isoch(&mut self, ep: u8, data: &mut [u8]) -> UsbResult<usize> {
        self.host.isoch(ep, data).map_err(|e| self.error(e))
    }
}
