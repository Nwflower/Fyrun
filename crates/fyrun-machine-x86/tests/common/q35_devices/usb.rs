use super::*;
use fyrun_devices::{
    PciSlot::Xhci,
    usb::{
        AudioClass, TouchContact, UsbAudioDevice, UsbDeviceBackend, UsbError, UsbSpeed,
        UsbTrackpad, XhciController, regs::*,
    },
};
use fyrun_host::{IpcListener, usb::*};
use fyrun_machine_x86::{
    HostUsbDeviceAdapter, USB_AUDIO_PORT, USB_HOST_PORT, USB_SUPER_PORT, USB_TRACKPAD_PORT,
};
use fyrun_types::{AudioBackend, AudioDirection, AudioFormat, VmmError};
use std::{
    io::Cursor,
    sync::{Arc, Mutex},
    thread,
    time::Instant,
};

const DEVICE_DESC: [u8; 18] = [
    18, 1, 0, 2, 0, 0, 0, 64, 0x36, 0x1b, 0x91, 0, 0, 1, 0, 0, 0, 1,
];
const GET: [u8; 8] = [128, 6, 0, 1, 0, 0, 18, 0];

#[derive(Default)]
struct Gadget {
    resets: usize,
    unplugged: bool,
    cancels: Vec<Option<u8>>,
    requests: Vec<HostUsbTransfer>,
}
impl HostUsbTransport for Gadget {
    fn speed(&self) -> HostUsbSpeed {
        HostUsbSpeed::Full
    }
    fn hotplug(&mut self) -> HostUsbResult<()> {
        Ok(())
    }
    fn unplug(&mut self) -> HostUsbResult<()> {
        self.unplugged = true;
        Ok(())
    }
    fn reset(&mut self) -> HostUsbResult<()> {
        self.resets += 1;
        Ok(())
    }
    fn cancel(&mut self, ep: Option<u8>) -> HostUsbResult<()> {
        self.cancels.push(ep);
        Ok(())
    }
    fn transfer(&mut self, t: HostUsbTransfer, b: &mut [u8]) -> HostUsbResult<usize> {
        self.requests.push(t);
        match t {
            HostUsbTransfer::Control([0, 5, ..]) => return Ok(0),
            HostUsbTransfer::Control(GET) => b.copy_from_slice(&DEVICE_DESC),
            HostUsbTransfer::Bulk(0x81) => b.fill(0x75),
            _ => return Err(HostUsbError::Stall),
        }
        Ok(b.len())
    }
}

fn serve(address: &IpcAddress) -> Gadget {
    let mut peer = Gadget::default();
    let mut cable = VirtualUsbCableGadget::connect(address, peer.speed(), &DEVICE_DESC).unwrap();
    let start = Instant::now();
    while !peer.unplugged {
        assert!(start.elapsed() < WAIT);
        if !cable.serve_one(&mut peer).unwrap() {
            thread::sleep(Duration::from_micros(100));
        }
    }
    peer
}

struct Playback(Arc<Mutex<Vec<u8>>>);
impl AudioBackend for Playback {
    fn direction(&self) -> AudioDirection {
        AudioDirection::Output
    }
    fn open_stream(&self, f: AudioFormat) -> Result<(), VmmError> {
        assert_eq!(
            (f.sample_rate_hz, f.channels, f.bits_per_sample),
            (48000, 2, 16)
        );
        Ok(())
    }
    fn close_stream(&self) -> Result<(), VmmError> {
        Ok(())
    }
    fn read_frames(&self, _: &mut [u8]) -> Result<usize, VmmError> {
        Err(VmmError::Unsupported("playback only"))
    }
    fn write_frames(&self, data: &[u8]) -> Result<usize, VmmError> {
        self.0.lock().unwrap().extend(data);
        Ok(data.len() / 4)
    }
}

const COMMAND: u64 = 0x1000;
const ERST: u64 = 0x2000;
const EVENTS: u64 = 0x3000;
const DCBAA: u64 = 0x4000;
const CTX: u64 = 0x5000;
const DATA: u64 = 0x6000;
const IOC: u32 = 1 << 5;
const DIR: u32 = 1 << 16;
fn trb(m: &Machine, addr: u64, ptr: u64, len: u32, kind: u32, flags: u32) {
    let words = [ptr as u32, (ptr >> 32) as u32, len, flags | kind << 10 | 1];
    dma(m, addr, words.map(u32::to_le_bytes).as_flattened());
}

struct Rings {
    event: u64,
    cmd: u64,
    slot: u32,
    ctrl: u64,
    ep: u64,
    hc: Arc<XhciController>,
}
impl Rings {
    fn start(m: &Machine, hc: Arc<XhciController>, ports: &[u8]) -> Self {
        assert_eq!(read(m, cfg(Xhci)), 0x000d_1b36);
        map(m, Xhci);
        for &port in ports {
            let addr = base(Xhci) + PORTSC + 16 * u64::from(port - 1);
            assert_eq!(read(m, addr) & 1, 1);
            write(m, addr, 16 | CSC);
        }
        dma(
            m,
            ERST,
            [EVENTS as u32, 0, 64, 0]
                .map(u32::to_le_bytes)
                .as_flattened(),
        );
        for (reg, val) in [
            (INTR + 8, 1),
            (INTR + 16, ERST),
            (INTR + 24, EVENTS),
            (INTR, 2),
            (DCBAAP, DCBAA),
            (CONFIG, 64),
            (CRCR, COMMAND | 1),
            (USBCMD, 5),
        ] {
            write(m, base(Xhci) + reg, val as u32);
        }
        hc.advance_microframes(USB2_RESET_MICROFRAMES).unwrap();
        for &port in ports {
            write(m, base(Xhci) + PORTSC + 16 * u64::from(port - 1), PRC);
        }
        write(m, base(Xhci) + USBCMD, 0);
        write(m, base(Xhci) + USBSTS, 24);
        write(m, base(Xhci) + INTR + 16, ERST as u32);
        write(m, base(Xhci) + INTR + 24, EVENTS as u32);
        write(m, base(Xhci) + USBCMD, 5);
        Self {
            event: EVENTS,
            cmd: COMMAND,
            slot: 0,
            ctrl: 0,
            ep: 0,
            hc,
        }
    }

    fn complete(&mut self, m: &Machine) {
        let start = Instant::now();
        while bytes::<1>(m, self.event + 12)[0] & 1 == 0 {
            assert!(start.elapsed() < WAIT, "event {:#x}", self.event);
            self.hc.advance_microframes(8).unwrap();
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            bytes::<1>(m, self.event + 11),
            [1],
            "event {:#x}",
            self.event
        );
        self.event += 16;
    }

    fn address(&mut self, m: &Machine, port: u8, dci: u32, ty: u32, pid: u8) {
        self.slot += 1;
        let slot = u64::from(self.slot);
        let output = 0x10000 + 0x4000 * slot;
        self.ctrl = output + 4096;
        self.ep = output + 8192;
        dma(m, DCBAA + slot * 8, &output.to_le_bytes());
        dma(m, CTX, &[0; 1024]);
        let word = |off, v: u32| dma(m, CTX + off, &v.to_le_bytes());
        word(4, 3);
        word(32, 1 << 27 | 1 << 20);
        word(36, u32::from(port) << 16);
        word(68, 64 << 16 | 4 << 3);
        word(72, self.ctrl as u32 | 1);
        trb(m, self.cmd, 0, 0, 9, 0);
        trb(m, self.cmd + 16, CTX, 0, 11, self.slot << 24);
        write(m, base(Xhci) + DB, 0);
        self.complete(m);
        self.complete(m);
        word(4, 1 | 1 << dci);
        word(32, dci << 27 | 1 << 20);
        let context = 32 * (1 + u64::from(dci));
        let size = if ty == 1 { 192 } else { 64 };
        word(context + 4, size << 16 | ty << 3);
        word(context + 8, self.ep as u32 | 1);
        trb(m, self.cmd + 32, CTX, 0, 12, self.slot << 24);
        write(m, base(Xhci) + DB, 0);
        self.complete(m);
        self.cmd += 48;
        self.request(m, GET);
        assert_eq!(bytes::<3>(m, DATA + 8), [0x36, 0x1b, pid]);
    }

    fn ring(&self, m: &Machine, dci: u32) {
        write(m, base(Xhci) + DB + 4 * u64::from(self.slot), dci);
    }

    fn request(&mut self, m: &Machine, s: [u8; 8]) {
        let len = u32::from(s[6]);
        let input = len > 0;
        trb(
            m,
            self.ctrl,
            u64::from_le_bytes(s),
            8,
            2,
            64 | if input { 3 << 16 } else { 0 },
        );
        self.ctrl += 16;
        if input {
            trb(m, self.ctrl, DATA, len, 3, DIR);
            self.ctrl += 16;
        }
        trb(m, self.ctrl, 0, 0, 4, IOC | if input { 0 } else { DIR });
        self.ctrl += 16;
        self.ring(m, 1);
        self.complete(m);
    }
}

pub fn enumerate_pcm_hid_and_ipc_cable_on_one_controller() {
    let address = address("usb");
    let listener = IpcListener::bind(&address).unwrap();
    thread::scope(|scope| {
        let peer = scope.spawn(|| serve(&address));
        let cable = VirtualUsbCableHost::accept(&listener, WAIT).unwrap();
        let (mut m, _) = machine();
        let pcm = Arc::new(Mutex::new(Vec::new()));
        let audio = UsbAudioDevice::new(
            AudioClass::Uac2,
            Some(Box::new(Playback(pcm.clone()))),
            None,
        )
        .unwrap();
        let hc = m.attach_usb_audio(audio).unwrap();
        assert!(Arc::ptr_eq(
            &hc,
            &m.attach_usb_trackpad(UsbTrackpad::default()).unwrap()
        ));
        assert!(Arc::ptr_eq(
            &hc,
            &m.attach_usb_host_transport(cable).unwrap()
        ));
        let mut r = Rings::start(
            &m,
            hc.clone(),
            &[USB_AUDIO_PORT, USB_TRACKPAD_PORT, USB_HOST_PORT],
        );
        r.address(&m, USB_AUDIO_PORT, 2, 1, 0x41);
        r.request(&m, [0, 9, 1, 0, 0, 0, 0, 0]);
        r.request(&m, [1, 11, 1, 0, 1, 0, 0, 0]);
        dma(&m, DATA, &[0x56; 192]);
        trb(&m, r.ep, DATA, 192, 5, IOC);
        r.ring(&m, 2);
        r.complete(&m);
        assert_eq!(*pcm.lock().unwrap(), [0x56; 192]);
        r.address(&m, USB_TRACKPAD_PORT, 3, 7, 0x42);
        r.request(&m, [0, 9, 1, 0, 0, 0, 0, 0]);
        trb(&m, r.ep, DATA, 35, 1, IOC);
        r.ring(&m, 3);
        let fingers: Vec<_> = (1..=5)
            .map(|id| TouchContact {
                id,
                x: 95,
                y: 735,
                tip: true,
                confidence: true,
            })
            .collect();
        hc.touch(USB_TRACKPAD_PORT, &fingers, true).unwrap();
        r.complete(&m);
        assert_eq!(bytes::<6>(&m, DATA + 1), [3, 1, 95, 0, 223, 2]);
        assert_eq!(bytes::<1>(&m, DATA + 31), [5]);
        assert_eq!(bytes::<1>(&m, DATA + 34), [1]);
        assert!(
            m.save(&mut Cursor::new(Vec::new()))
                .unwrap_err()
                .to_string()
                .contains("detach USB")
        );
        r.address(&m, USB_HOST_PORT, 3, 6, 0x91);
        trb(&m, r.ep, DATA, 64, 1, IOC);
        r.ring(&m, 3);
        r.complete(&m);
        assert_eq!(bytes::<64>(&m, DATA), [0x75; 64]);
        hc.unplug(USB_HOST_PORT).unwrap();
        let peer = peer.join().unwrap();
        assert!(peer.resets > 0 && peer.cancels.contains(&None));
        assert!(peer.requests.contains(&HostUsbTransfer::Control(GET)));
        assert!(peer.requests.contains(&HostUsbTransfer::Bulk(0x81)));
        let image = save(&mut m);
        m.restore(&mut Cursor::new(image)).unwrap();
        hc.touch(USB_TRACKPAD_PORT, &[], false).unwrap();
    });
}

pub fn audio_class_or_port_changes_must_be_reversible() {
    let (mut m, _) = machine();
    let hc = m.attach_xhci().unwrap();
    let empty = save(&mut m);
    m.attach_usb_audio(UsbAudioDevice::default()).unwrap();
    let uac1 = save(&mut m);
    assert!(m.restore(&mut Cursor::new(&empty)).is_err());
    m.restore(&mut Cursor::new(&uac1)).unwrap();
    hc.unplug(USB_AUDIO_PORT).unwrap();
    assert!(m.restore(&mut Cursor::new(&uac1)).is_err());
    m.restore(&mut Cursor::new(&empty)).unwrap();
    m.attach_usb_audio(UsbAudioDevice::new(AudioClass::Uac2, None, None).unwrap())
        .unwrap();
    let uac2 = save(&mut m);
    assert!(m.restore(&mut Cursor::new(&uac1)).is_err());
    m.restore(&mut Cursor::new(&uac2)).unwrap();
}

struct Errors(HostUsbSpeed);
impl HostUsbTransport for Errors {
    fn speed(&self) -> HostUsbSpeed {
        self.0
    }
    fn hotplug(&mut self) -> HostUsbResult<()> {
        Err(HostUsbError::Disconnected)
    }
    fn unplug(&mut self) -> HostUsbResult<()> {
        Err(HostUsbError::Host("unplug".into()))
    }
    fn reset(&mut self) -> HostUsbResult<()> {
        Err(HostUsbError::Protocol)
    }
    fn cancel(&mut self, ep: Option<u8>) -> HostUsbResult<()> {
        assert_eq!(ep, Some(0x81));
        Err(HostUsbError::Transaction)
    }
    fn transfer(&mut self, t: HostUsbTransfer, b: &mut [u8]) -> HostUsbResult<usize> {
        match t {
            HostUsbTransfer::Interrupt(0x81) => Err(HostUsbError::Nak),
            HostUsbTransfer::Isoch(1) => Err(HostUsbError::Babble),
            HostUsbTransfer::Bulk(2) => Ok(b.len() + 1),
            _ => Err(HostUsbError::Stall),
        }
    }
}
pub fn failed_first_hotplug_keeps_pci_slot_free() {
    let (mut m, _) = machine();
    assert!(
        m.attach_usb_host_transport(Errors(HostUsbSpeed::Super))
            .is_err()
    );
    assert_eq!(read(&m, cfg(Xhci)), u32::MAX);
    let hc = m.attach_xhci().unwrap();
    assert!(
        m.attach_usb_host_transport(Errors(HostUsbSpeed::Full))
            .is_err()
    );
    assert!(Arc::ptr_eq(
        &hc,
        &m.attach_usb_audio(UsbAudioDevice::default()).unwrap()
    ));
    let mut r = Rings::start(&m, hc, &[USB_AUDIO_PORT]);
    r.address(&m, USB_AUDIO_PORT, 2, 1, 0x40);
}

pub fn adapter_preserves_endpoint_direction_speeds_and_errors() {
    for (host, speed, port) in [
        (HostUsbSpeed::Low, UsbSpeed::Low, USB_HOST_PORT),
        (HostUsbSpeed::Full, UsbSpeed::Full, USB_HOST_PORT),
        (HostUsbSpeed::High, UsbSpeed::High, USB_HOST_PORT),
        (HostUsbSpeed::Super, UsbSpeed::Super, USB_SUPER_PORT),
    ] {
        let mut a = HostUsbDeviceAdapter::new(Errors(host));
        assert_eq!((a.speed(), a.port()), (speed, port));
        for err in [a.hotplug(), a.reset(), a.cancel(Some(0x81)), a.unplug()] {
            assert_eq!(err, Err(UsbError::Transaction));
        }
        assert_eq!(a.interrupt(0x81, &mut [0; 8]), Err(UsbError::Nak));
        assert_eq!(a.isoch(1, &mut [0; 8]), Err(UsbError::Babble));
        assert_eq!(a.bulk(2, &mut [0; 8]), Err(UsbError::Babble));
        assert_eq!(a.control(GET, &mut [0; 18]), Err(UsbError::Stall));
    }
}
