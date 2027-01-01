//! Q35 xHCI connectors 4, 5 and 6. The first three remain reserved for
//! keyboard, tablet and Bluetooth. SuperSpeed uses the companion port.
use crate::{Machine, Result, device};
use fyrun_devices::usb::{
    TouchContact, UsbAudioDevice, UsbDeviceBackend, UsbError, UsbResult, UsbSpeed, UsbTrackpad,
    XhciController,
};
use fyrun_host::usb::{HostUsbError, HostUsbSpeed, HostUsbTransport};
use std::sync::Arc;

pub const USB_AUDIO_PORT: u8 = 11;
pub const USB_TRACKPAD_PORT: u8 = 12;
pub const USB_HOST_PORT: u8 = 13;
pub const USB_SUPER_PORT: u8 = USB_HOST_PORT - 7;

pub struct HostUsbDeviceAdapter<T: HostUsbTransport>(T);

impl<T: HostUsbTransport> HostUsbDeviceAdapter<T> {
    pub fn new(transport: T) -> Self {
        Self(transport)
    }

    pub fn port(&self) -> u8 {
        match self.speed() {
            UsbSpeed::Super => USB_SUPER_PORT,
            _ => USB_HOST_PORT,
        }
    }
}

fn usb_error(error: HostUsbError) -> UsbError {
    match error {
        HostUsbError::Nak => UsbError::Nak,
        HostUsbError::Stall => UsbError::Stall,
        HostUsbError::Babble => UsbError::Babble,
        HostUsbError::Transaction
        | HostUsbError::Disconnected
        | HostUsbError::Protocol
        | HostUsbError::Host(_) => UsbError::Transaction,
    }
}

fn count(n: usize, capacity: usize) -> UsbResult<usize> {
    if n <= capacity {
        Ok(n)
    } else {
        Err(UsbError::Babble)
    }
}

impl<T: HostUsbTransport> UsbDeviceBackend for HostUsbDeviceAdapter<T> {
    fn speed(&self) -> UsbSpeed {
        match self.0.speed() {
            HostUsbSpeed::Low => UsbSpeed::Low,
            HostUsbSpeed::Full => UsbSpeed::Full,
            HostUsbSpeed::High => UsbSpeed::High,
            HostUsbSpeed::Super => UsbSpeed::Super,
        }
    }
    fn hotplug(&mut self) -> UsbResult<()> {
        self.0.hotplug().map_err(usb_error)
    }
    fn unplug(&mut self) -> UsbResult<()> {
        self.0.unplug().map_err(usb_error)
    }
    fn reset(&mut self) -> UsbResult<()> {
        self.0.reset().map_err(usb_error)
    }
    fn cancel(&mut self, ep: Option<u8>) -> UsbResult<()> {
        self.0.cancel(ep).map_err(usb_error)
    }
    fn control(&mut self, setup: [u8; 8], data: &mut [u8]) -> UsbResult<usize> {
        count(self.0.control(setup, data).map_err(usb_error)?, data.len())
    }
    fn bulk(&mut self, ep: u8, data: &mut [u8]) -> UsbResult<usize> {
        count(self.0.bulk(ep, data).map_err(usb_error)?, data.len())
    }
    fn interrupt(&mut self, ep: u8, data: &mut [u8]) -> UsbResult<usize> {
        count(self.0.interrupt(ep, data).map_err(usb_error)?, data.len())
    }
    fn isoch(&mut self, ep: u8, data: &mut [u8]) -> UsbResult<usize> {
        count(self.0.isoch(ep, data).map_err(usb_error)?, data.len())
    }
}

impl Machine {
    fn attach_usb(
        &mut self,
        attach: impl FnOnce(&XhciController) -> Result<()>,
    ) -> Result<Arc<XhciController>> {
        let Some(hc) = &self.endpoints.xhci else {
            return self.install_xhci(attach);
        };
        self.idle()?;
        attach(hc)?;
        Ok(hc.clone())
    }

    /// Unplug the selected port before migration. Host transfers have no
    /// portable in-flight state, including on a virtual cable.
    pub fn attach_usb_host_transport(
        &mut self,
        transport: impl HostUsbTransport + 'static,
    ) -> Result<Arc<XhciController>> {
        let adapter = HostUsbDeviceAdapter::new(transport);
        self.attach_usb(|hc| hc.attach_backend(adapter.port(), Box::new(adapter)))
    }

    pub fn attach_usb_audio(&mut self, audio: UsbAudioDevice) -> Result<Arc<XhciController>> {
        self.attach_usb(|hc| hc.attach_audio(USB_AUDIO_PORT, audio))
    }

    pub fn attach_usb_trackpad(
        &mut self,
        mut trackpad: UsbTrackpad,
    ) -> Result<Arc<XhciController>> {
        // The native xHCI attachment constructs its own migratable HID.
        // Transfer pending contacts in order, with fresh bus configuration.
        trackpad
            .control([0, 9, 1, 0, 0, 0, 0, 0], &mut [])
            .map_err(|e| device(format!("trackpad configuration: {e:?}")))?;
        let apple = trackpad.is_apple();
        self.attach_usb(|hc| {
            if apple {
                hc.attach_apple_trackpad(USB_TRACKPAD_PORT)?;
            } else {
                hc.attach_trackpad(USB_TRACKPAD_PORT)?;
            }
            if let Err(e) = replay_contacts(&mut trackpad, hc) {
                hc.unplug(USB_TRACKPAD_PORT)?;
                return Err(e);
            }
            Ok(())
        })
    }
}

fn replay_contacts(pad: &mut UsbTrackpad, hc: &XhciController) -> Result<()> {
    let mut report = pad.report();
    loop {
        match pad.interrupt(0x81, &mut report) {
            Err(UsbError::Nak) => return Ok(()),
            Ok(n) if n == report.len() && report[31] <= 5 => {}
            result => return Err(device(format!("trackpad report: {result:?}"))),
        }
        let contacts: Vec<_> = report[1..31]
            .as_chunks::<6>()
            .0
            .iter()
            .take(usize::from(report[31]))
            .map(|c| TouchContact {
                id: c[1],
                tip: c[0] & 1 != 0,
                confidence: c[0] & 2 != 0,
                x: u16::from_le_bytes([c[2], c[3]]),
                y: u16::from_le_bytes([c[4], c[5]]),
            })
            .collect();
        hc.touch(USB_TRACKPAD_PORT, &contacts, report[34] != 0)?;
    }
}
