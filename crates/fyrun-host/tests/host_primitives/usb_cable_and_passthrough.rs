use fyrun_host::{IpcAddress, IpcListener, IpcStream, usb::*};
use std::{
    io::Write,
    thread,
    time::{Duration, Instant},
};
const WAIT: Duration = Duration::from_secs(4);
const DEVICE: [u8; 18] = [
    18, 1, 0, 2, 0, 0, 0, 64, 0x36, 0x1b, 0x91, 0, 0, 1, 0, 0, 0, 1,
];
const SETUP: [u8; 8] = [128, 6, 0, 1, 0, 0, 18, 0];
#[derive(Default)]
struct Peer {
    data: Vec<u8>,
    writes: usize,
    interrupts: usize,
    cancels: Vec<Option<u8>>,
    resets: usize,
    unplugged: bool,
}
impl HostUsbTransport for Peer {
    fn speed(&self) -> HostUsbSpeed {
        HostUsbSpeed::High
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
        match t {
            HostUsbTransfer::Control(SETUP) => b.copy_from_slice(&DEVICE),
            HostUsbTransfer::Control([0, 5, ..]) => return Ok(0),
            HostUsbTransfer::Bulk(2) => {
                self.data = b.to_vec();
                self.writes += 1;
            }
            HostUsbTransfer::Bulk(0x81) => {
                b[..self.data.len()].copy_from_slice(&self.data);
                return Ok(self.data.len());
            }
            HostUsbTransfer::Interrupt(0x83) => {
                self.interrupts += 1;
                if self.interrupts == 1 {
                    return Err(HostUsbError::Nak);
                }
                b.fill(0xa1)
            }
            HostUsbTransfer::Isoch(0x84) => b.fill(0x37),
            _ => return Err(HostUsbError::Stall),
        }
        Ok(b.len())
    }
}
fn listen(name: &str) -> (IpcAddress, IpcListener) {
    let name = format!("reims-cable-{}-{name}", std::process::id());
    #[cfg(windows)]
    let address = IpcAddress::local(&name).unwrap();
    #[cfg(target_os = "linux")]
    let address = IpcAddress::UnixSocket(
        std::env::var_os("XDG_RUNTIME_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| "../../.debug".into())
            .join(name),
    );
    let listener = IpcListener::bind(&address).unwrap();
    (address, listener)
}
fn retry(mut op: impl FnMut() -> HostUsbResult<usize>) -> HostUsbResult<usize> {
    let start = Instant::now();
    loop {
        match op() {
            Err(HostUsbError::Nak) if start.elapsed() < WAIT => {
                thread::sleep(Duration::from_millis(1))
            }
            r => return r,
        }
    }
}
#[test]
fn hotplug_descriptor_mux_duplex_cancel_reset_and_reconnect() {
    let (address, listener) = listen("mux");
    for _ in 0..2 {
        let address = address.clone();
        thread::scope(|scope| {
            let task = scope.spawn(move || {
                let mut peer = Peer::default();
                let mut gadget =
                    VirtualUsbCableGadget::connect(&address, peer.speed(), &DEVICE).unwrap();
                let start = Instant::now();
                while !peer.unplugged {
                    assert!(start.elapsed() < WAIT);
                    if !gadget.serve_one(&mut peer).unwrap() {
                        thread::sleep(Duration::from_micros(100))
                    }
                }
                peer
            });
            let mut h = VirtualUsbCableHost::accept(&listener, WAIT).unwrap();
            h.hotplug().unwrap();
            assert_eq!(h.speed(), HostUsbSpeed::High);
            assert_eq!(h.descriptors(), DEVICE);
            assert_eq!(h.control([0, 5, 1, 0, 0, 0, 0, 0], &mut []), Ok(0));
            let mut desc = [0; 18];
            assert_eq!(retry(|| h.control(SETUP, &mut desc)), Ok(18));
            assert_eq!(desc, DEVICE);
            let mut mux = vec![0, 0, 0, 6, 0, 0, 0, 16, 0, 1, 0, 2, 1, 2, 3, 4];
            assert_eq!(h.bulk(2, &mut mux), Err(HostUsbError::Nak));
            assert_eq!(retry(|| h.bulk(2, &mut mux)), Ok(16));
            let mut buf = [0xcc; 64];
            assert_eq!(retry(|| h.bulk(0x81, &mut buf)), Ok(16));
            assert_eq!(&buf[..16], mux);
            assert_eq!(buf[16], 0xcc);
            assert_eq!(retry(|| h.interrupt(0x83, &mut buf)), Ok(64));
            assert_eq!(buf, [0xa1; 64]);
            assert_eq!(h.isoch(0x84, &mut buf), Ok(64));
            assert_eq!(buf, [0x37; 64]);
            assert_eq!(retry(|| h.bulk(0x85, &mut buf)), Err(HostUsbError::Stall));
            assert_eq!(h.bulk(0x81, &mut buf), Err(HostUsbError::Nak));
            h.cancel(Some(0x81)).unwrap();
            h.cancel(None).unwrap();
            h.reset().unwrap();
            let mut big = vec![0xab; MAX_USB_TRANSFER];
            assert_eq!(retry(|| h.bulk(2, &mut big)), Ok(MAX_USB_TRANSFER));
            big.fill(0);
            assert_eq!(retry(|| h.bulk(0x81, &mut big)), Ok(MAX_USB_TRANSFER));
            assert!(big.iter().all(|&b| b == 0xab));
            big.push(1);
            assert_eq!(h.bulk(2, &mut big), Err(HostUsbError::Babble));
            h.unplug().unwrap();
            assert_eq!(h.reset(), Err(HostUsbError::Disconnected));
            let peer = task.join().unwrap();
            assert_eq!(peer.writes, 2);
            assert_eq!(peer.interrupts, 2);
            assert_eq!(peer.cancels, [Some(0x81), None]);
            assert_eq!(peer.resets, 1);
        });
    }
}
#[test]
fn abrupt_eof_and_oversized_header_close_session() {
    let (addr, listener) = listen("bad");
    let mut raw = IpcStream::connect(&addr, WAIT).unwrap();
    let mut frame = [0; 20];
    frame[..4].copy_from_slice(b"UCB1");
    frame[4] = 1;
    frame[5] = 1;
    frame[8..12].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
    raw.write_all(&frame).unwrap();
    assert!(matches!(
        VirtualUsbCableHost::accept(&listener, WAIT),
        Err(HostUsbError::Protocol)
    ));
    drop(raw);
    for _ in 0..2 {
        let gadget = VirtualUsbCableGadget::connect(&addr, HostUsbSpeed::Full, &DEVICE).unwrap();
        let mut host = VirtualUsbCableHost::accept(&listener, WAIT).unwrap();
        drop(gadget);
        assert!(host.reset().is_err());
        assert_eq!(host.reset(), Err(HostUsbError::Disconnected));
    }
}
#[test]
fn physical_open_fails_closed() {
    #[cfg(windows)]
    {
        assert!(winusb::WinUsb::open("").is_err());
        assert!(winusb::WinUsb::open(r"\\?\USB#VID_FFFF&PID_FFFF#missing-reims-device").is_err());
    }
    #[cfg(target_os = "linux")]
    {
        assert!(usbfs::UsbFs::open(0, 0, 0).is_err());
        assert!(usbfs::UsbFs::open(999, 127, 0).is_err());
    }
}
