use fyrun_devices::{
    PciSlot,
    usb::{XhciController, regs::*},
    virtio::NetBackend,
    wireless::{BtBackend, WirelessState, WlanBackend, awdl, wire},
};
use fyrun_host::{
    IpcAddress,
    wireless::{WirelessBusHub, WirelessBusPeer},
};
use fyrun_hypervisor::MockHypervisorVm;
use fyrun_machine_x86::{
    BT_PORT, Boot, HostBtAdapter, HostWlanAdapter, Machine, MachineBuilder, Topology,
    X86GuestProfile,
};
use fyrun_types::{BusAccessResult::Handled, Gpa, MsiMessage};
use std::{
    io::Cursor,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

const WLAN: u64 = 0xc000_0000;
const USB: u64 = WLAN + 0x10000;
const PCI: u64 = 0xe000_0000;
const CFG: u64 = PCI + (0x1c << 15);
const EP0: u64 = 0x7000;
const EP1: u64 = 0x8000;
const BUF: u64 = 0x9000;
const TX: u64 = 0x11000;
const RX: u64 = 0x12000;
const EVENT: u64 = 0x14000;
const SLOT: u32 = 1 << 24;
const TIMEOUT: Duration = Duration::from_secs(6);

fn bus(tag: &str) -> (WirelessBusHub, IpcAddress) {
    let name = format!("q35-rf-{tag}-{}", std::process::id());
    #[cfg(windows)]
    let addr = IpcAddress::local(&name).unwrap();
    #[cfg(target_os = "linux")]
    let addr = IpcAddress::UnixSocket(std::path::Path::new("../../.debug").join(name));
    (WirelessBusHub::bind(&addr).unwrap(), addr)
}
fn identity(n: u8) -> [u8; 6] {
    [2, 0x52, 0x46, 0, 0, n]
}
fn wait(mut f: impl FnMut() -> bool) {
    let start = Instant::now();
    while !f() {
        assert!(
            start.elapsed() < TIMEOUT,
            "timed out waiting for wireless completion"
        );
        thread::sleep(Duration::from_millis(1));
    }
}
struct Vm {
    m: Machine,
    hc: Arc<XhciController>,
    hv: Arc<MockHypervisorVm>,
}
impl Vm {
    fn new(addr: &IpcAddress, n: u8) -> Self {
        let t = Topology::new(
            X86GuestProfile::MacOsQ35.blueprint(1).unwrap(),
            4 << 20,
            None,
        )
        .unwrap();
        let hv = Arc::new(MockHypervisorVm::default());
        let mut m = Machine::new(t, hv.clone(), Boot::Manual).unwrap();
        let hc = m.attach_xhci().unwrap();
        let peer = WirelessBusPeer::connect(addr, identity(n)).unwrap();
        let m = MachineBuilder::new(m).wireless(peer, None).unwrap().build();
        let vm = Self { m, hc, hv };
        assert_eq!(vm.read(CFG), 0x5248_1234);
        assert_eq!(vm.read(CFG + 0x40), 0x11);
        vm.write(CFG + 16, u32::MAX);
        assert_eq!(vm.read(CFG + 16), 0xffff_e000);
        vm.write(CFG + 16, WLAN as u32);
        vm.write(CFG + 4, 6);
        assert_eq!(vm.read(WLAN), wire::MAGIC);
        let cfg = PCI + ((PciSlot::Xhci as u64) << 15);
        vm.write(cfg + 16, USB as u32);
        vm.write(cfg + 4, 6);
        vm
    }
    fn read(&self, p: u64) -> u32 {
        let mut b = [0; 4];
        assert_eq!(self.m.bus().mmio_read(Gpa(p), &mut b), Handled);
        u32::from_le_bytes(b)
    }
    fn write(&self, p: u64, v: u32) {
        assert_eq!(
            self.m.bus().mmio_write(Gpa(p), &v.to_le_bytes()),
            Handled,
            "{p:x} <- {v:x}"
        );
    }
    fn put(&self, p: u64, b: &[u8]) {
        self.m.memory().write_gpa(Gpa(p), b).unwrap();
    }
    fn word(&self, p: u64, v: u32) {
        self.put(p, &v.to_le_bytes());
    }
    fn get(&self, p: u64, n: usize) -> Vec<u8> {
        let mut data = vec![0; n];
        self.m.memory().read_gpa(Gpa(p), &mut data).unwrap();
        data
    }
    fn value(&self, p: u64) -> u32 {
        u32::from_le_bytes(self.get(p, 4).try_into().unwrap())
    }
    fn trb(&self, p: u64, ptr: u64, n: u32, kind: u32, flags: u32) {
        self.put(p, &ptr.to_le_bytes());
        self.word(p + 8, n);
        self.word(p + 12, kind << 10 | flags | 1);
    }
    fn usb(&self) {
        let port = USB + PORTSC + 16 * u64::from(BT_PORT - 1);
        assert_eq!(self.read(port) & 1, 1);
        self.write(port, 16 | CSC);
        self.word(0x2000, 0x3000);
        self.word(0x2008, 64);
        self.write(USB + INTR + 8, 1);
        for (off, v) in [
            (INTR + 16, 0x2000u64),
            (INTR + 24, 0x3000),
            (DCBAAP, 0x4000),
            (CRCR, 0x1001),
        ] {
            assert_eq!(
                self.m.bus().mmio_write(Gpa(USB + off), &v.to_le_bytes()),
                Handled
            );
        }
        self.write(USB + CONFIG, 64);
        self.write(USB + USBCMD, 5);
        self.hc.advance_microframes(USB2_RESET_MICROFRAMES).unwrap();
        self.write(port, PRC);
        self.write(USB + USBCMD, 0);
        self.write(USB + USBSTS, 24);
        for (off, v) in [(INTR + 16, 0x2000u64), (INTR + 24, 0x3000)] {
            assert_eq!(
                self.m.bus().mmio_write(Gpa(USB + off), &v.to_le_bytes()),
                Handled
            );
        }
        self.write(USB + USBCMD, 5);
        self.word(0x4008, 0x6000);
        self.word(0x5004, 3);
        self.word(0x5020, 1 << 27 | 1 << 20);
        self.word(0x5024, u32::from(BT_PORT) << 16);
        self.word(0x5044, 64 << 16 | 4 << 3);
        self.word(0x5048, EP0 as u32 | 1);
        self.trb(0x1000, 0, 0, 9, 0);
        self.trb(0x1010, 0x5000, 0, 11, SLOT);
        self.write(USB + DB, 0);
        self.word(0x5004, 9);
        self.word(0x5020, 3 << 27 | 1 << 20);
        self.word(0x5084, 16 << 16 | 7 << 3);
        self.word(0x5088, EP1 as u32 | 1);
        self.trb(0x1020, 0x5000, 0, 12, SLOT);
        self.write(USB + DB, 0);
        for i in 0..3 {
            assert_eq!(self.value(0x3008 + i * 16) >> 24, 1);
        }
        self.control(0, [128, 6, 0, 1, 0, 0, 18, 0], &[]);
        assert_eq!(self.get(BUF + 8, 4), [0x5c, 10, 0xe8, 0x21]);
        self.control(1, [0, 9, 1, 0, 0, 0, 0, 0], &[]);
    }
    fn control(&self, index: u64, setup: [u8; 8], data: &[u8]) {
        let p = EP0 + index * 48;
        let input = setup[0] & 128 != 0;
        let len = setup[6] as u32;
        let trt = if len == 0 {
            0
        } else if input {
            3
        } else {
            2
        };
        self.trb(p, u64::from_le_bytes(setup), 8, 2, 64 | trt << 16);
        let mut status = p + 16;
        if len != 0 {
            self.put(BUF, data);
            self.trb(status, BUF, len, 3, if input { 1 << 16 } else { 0 });
            status += 16;
        }
        self.trb(status, 0, 0, 4, 32 | if !input { 1 << 16 } else { 0 });
        self.write(USB + DB + 4, 1);
    }
    fn hci(&self, index: u64, op: u8, p: &[u8]) {
        let mut cmd = vec![op, 32, p.len() as u8];
        cmd.extend(p);
        // SET_CONFIGURATION consumes two TRBs. Subsequent controls use three.
        let start = EP0 + 80 + index * 48;
        self.put(BUF, &cmd);
        self.trb(
            start,
            u64::from_le_bytes([32, 0, 0, 0, 0, 0, cmd.len() as u8, 0]),
            8,
            2,
            64 | 2 << 16,
        );
        self.trb(start + 16, BUF, cmd.len() as u32, 3, 0);
        self.trb(start + 32, 0, 0, 4, 32 | 1 << 16);
        self.write(USB + DB + 4, 1);
    }
    fn interrupt(&self, index: u64, n: u32) -> u64 {
        let ptr = 0xa000 + index * 256;
        self.trb(EP1 + index * 16, ptr, n, 1, 32);
        self.write(USB + DB + 4, 3);
        ptr
    }
    fn rings(&self, msix: bool) {
        if msix {
            self.write(WLAN + 0x1000, 0xfee0_0000);
            self.write(WLAN + 0x1008, 0x52);
            self.write(WLAN + 0x100c, 0);
            self.write(CFG + 0x40, 0x8000_0000);
        }
        self.word(0x10000, 1);
        self.word(0x10004, 4);
        for (i, size) in wire::AWDL_MIN.into_iter().enumerate() {
            let p = 0x10008 + i as u64 * 16;
            let ring = TX + i as u64 * 4096;
            self.word(p, ring as u32);
            self.word(p + 8, 16);
            self.word(p + 12, size);
            for j in 0..16 {
                self.word(
                    ring + 128 + j * 16,
                    0x20000 + (i as u32 * 16 + j as u32) * 4096,
                );
            }
        }
        self.word(EVENT + 68, u32::MAX);
        self.write(WLAN + 0x40, 0x10000);
        self.write(WLAN + 0x48, 1);
        assert_eq!(self.read(WLAN + 0x4c), wire::RUNNING);
    }
    fn send(&self, bytes: &[u8], i: u64) {
        self.put(0x20000 + i * 4096, bytes);
        self.word(TX + 136 + 16 * i, bytes.len() as u32);
        self.word(TX, i as u32 + 1);
        self.write(WLAN + 0x50, 1);
    }
}
fn mdns() -> Vec<u8> {
    let mut frame = vec![0x33, 0x33, 0, 0, 0, 0xfb];
    frame.extend(identity(1));
    frame.extend([0x86, 0xdd, 0x60, 0, 0, 0, 0, 0, 17, 255]);
    frame.extend([0xfe, 0x80]);
    frame.extend([0; 13]);
    frame.push(1);
    frame.extend([0xff, 2]);
    frame.extend([0; 13]);
    frame.push(0xfb);
    frame.extend([0x14, 0xe9, 0x14, 0xe9, 0, 0, 0, 0]);
    frame.extend([0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    frame.extend(b"\x08_airdrop\x04_tcp\x05local\0\0\x0c\0\x01");
    let len = (frame.len() - 54) as u16;
    frame[18..20].copy_from_slice(&len.to_be_bytes());
    frame[58..60].copy_from_slice(&len.to_be_bytes());
    let mut sum = u32::from(len) + 17;
    for c in frame[22..].chunks(2) {
        sum += u16::from_be_bytes([c[0], c.get(1).copied().unwrap_or(0)]) as u32;
    }
    while sum > 65535 {
        sum = (sum >> 16) + (sum & 65535);
    }
    frame[60..62].copy_from_slice(&(!(sum as u16)).to_be_bytes());
    frame
}
#[test]
fn two_q35_usb_ble_awdl_msix_and_transactional_restore() {
    let (_hub, addr) = bus("pair");
    let a = Vm::new(&addr, 1);
    let mut b = Vm::new(&addr, 2);
    let fault = Arc::new(ResumeFault::default());
    b.m.attach_virtio_net(fault.clone(), identity(42)).unwrap();
    a.usb();
    b.usb();
    b.hci(0, 0x0c, &[1, 1]);
    assert_eq!(b.get(b.interrupt(0, 6), 6), [14, 4, 1, 12, 32, 0]);
    let rx = b.interrupt(1, 38);
    assert_eq!(b.get(rx, 1), [0]);
    let mut beacon = vec![23, 255, 76, 0, 5, 18];
    beacon.extend(0..18);
    let mut data = vec![24];
    data.extend(&beacon);
    data.resize(32, 0);
    a.hci(0, 8, &data);
    a.hci(1, 10, &[1]);
    let mut h4 = vec![4, 62, 36, 2, 1, 0, 0];
    h4.extend(identity(1));
    h4.push(24);
    h4.extend(&beacon);
    h4.push(214);
    wait(|| b.get(rx, 38) == h4[1..]);
    a.rings(true);
    b.rings(true);
    wait(|| a.value(EVENT) > 0 && b.value(EVENT) > 0);
    let event = b.get(0x50000, b.value(EVENT + 136) as usize);
    assert!(matches!(
        awdl::Event::decode(&event).unwrap().1,
        awdl::Event::Clock { .. }
    ));
    let req = awdl::Request::Send {
        to: identity(2),
        subtype: 1,
        when: 0,
        window: 0,
        offset: 0,
        within: 0,
        records: b"action",
    }
    .encode(91)
    .unwrap();
    a.put(0x40000, &req);
    a.word(0x13000 + 136, req.len() as u32);
    a.word(0x13000, 1);
    a.write(WLAN + 0x50, 1);
    wait(|| b.value(EVENT) == 2);
    let action = b.get(0x51000, b.value(EVENT + 152) as usize);
    assert!(matches!(awdl::Event::decode(&action).unwrap().1,
        awdl::Event::Frame{from,body,..} if from==identity(1) && body==b"action"));
    let frame = mdns();
    a.send(&frame, 0);
    wait(|| b.value(RX) == 1);
    assert_eq!(b.value(RX + 136) as usize, frame.len());
    assert_eq!(b.get(0x30000, frame.len()), frame);
    wait(|| {
        b.hv.take_msi().unwrap().contains(&MsiMessage {
            address: 0xfee00000,
            data: 0x52,
        })
    });
    b.hci(1, 0x0c, &[0, 0]);
    let mut snapshot = Cursor::new(vec![]);
    let sections = b.m.save(&mut snapshot).unwrap();
    assert!(
        sections
            .iter()
            .any(|s| s.device_kind == "reims-wlan" && s.instance_id == "00:1c.0-gsi16")
    );
    assert!(sections.iter().any(|s| s.device_kind == "xhci"));
    b.put(0x30000, b"live");
    assert_eq!(b.get(b.interrupt(2, 6), 6), [14, 4, 1, 12, 32, 0]);
    for marker in [b"HWL1", b"HBT1"] {
        let mut corrupted = snapshot.get_ref().clone();
        let at = corrupted.windows(4).rposition(|w| w == marker).unwrap();
        corrupted[at + 4] ^= 1;
        assert!(b.m.restore(&mut Cursor::new(corrupted)).is_err());
        assert_eq!(b.get(0x30000, 4), b"live");
        assert_eq!(b.read(WLAN + 0x4c), wire::RUNNING);
    }
    // Fail after replay of the candidate and xHCI resume. Undo must keep
    // the consumed EP1 TD, its dequeue pointer, RAM and WLAN BAR intact.
    b.put(0xa200, b"before");
    fault.0.store(true, std::sync::atomic::Ordering::SeqCst);
    let err =
        b.m.restore(&mut Cursor::new(snapshot.get_ref()))
            .unwrap_err();
    assert!(err.to_string().contains("injected MAC failure"), "{err}");
    assert!(!err.to_string().contains("rollback failed"), "{err}");
    assert_eq!(b.get(0x30000, 4), b"live");
    assert_eq!(b.get(0xa200, 6), b"before");
    assert_eq!(b.read(WLAN + 0x4c), wire::RUNNING);
    b.hci(2, 0x0c, &[0, 0]);
    assert_eq!(b.get(b.interrupt(3, 6), 6), [14, 4, 1, 12, 32, 0]);

    snapshot.set_position(0);
    b.m.restore(&mut snapshot).unwrap();
    assert_eq!(b.get(0x30000, frame.len()), frame);
    assert_eq!(b.get(b.interrupt(2, 6), 6), [14, 4, 1, 12, 32, 0]);
    a.send(&frame, 1);
    wait(|| b.value(RX) == 2);
    assert_eq!(b.get(0x31000, frame.len()), frame);
    b.m.close().unwrap();
    a.m.close().unwrap();
}

#[derive(Default)]
struct ResumeFault(std::sync::atomic::AtomicBool);
impl NetBackend for ResumeFault {
    fn link_up(&self) -> Result<bool, fyrun_types::VmmError> {
        Ok(false)
    }
    fn receive(&self) -> Result<Option<Vec<u8>>, fyrun_types::VmmError> {
        Ok(None)
    }
    fn send(&self, _: &[u8]) -> Result<fyrun_devices::virtio::SendOutcome, fyrun_types::VmmError> {
        Err(fyrun_types::VmmError::Device("unexpected TX".into()))
    }
    fn set_mac(&self, _: [u8; 6]) -> Result<(), fyrun_types::VmmError> {
        if self.0.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return Err(fyrun_types::VmmError::Device("injected MAC failure".into()));
        }
        Ok(())
    }
}

#[test]
fn intx_fallback_and_stop() {
    let (_hub, addr) = bus("legacy");
    let a = Vm::new(&addr, 3);
    assert_eq!(a.read(CFG + 0x3c), 0x110);
    a.write(0xfec00000, 0x30);
    a.write(0xfec00010, 0x8055);
    a.rings(false);
    a.send(&mdns(), 0);
    wait(|| a.hv.take_msi().unwrap().iter().any(|m| m.data == 0xc055));
    a.write(WLAN + 0x48, 0);
    assert_eq!(a.read(WLAN + 0x1800), 0);
}

#[test]
fn adapter_quiesce_bounds_and_loopback() {
    let (_hub, addr) = bus("state");
    let peer = Arc::new(WirelessBusPeer::connect(&addr, identity(4)).unwrap());
    let wlan = HostWlanAdapter::new(peer.clone(), None).unwrap();
    let bt = HostBtAdapter::new(peer);
    let frame = mdns();
    wlan.send(&frame).unwrap();
    bt.write(&[1, 9, 16, 0]).unwrap();
    let mut prefix = [0; 3];
    bt.read(&mut prefix).unwrap();
    assert_eq!(prefix, [4, 14, 10]);
    for adapter in [&wlan as &dyn WirelessState, &bt] {
        let mut state = [0; 65536];
        assert!(adapter.save_state(&mut state).is_err());
        adapter.quiesce().unwrap();
        let n = adapter.save_state(&mut state).unwrap();
        assert!(adapter.validate_state(&state[..n - 1]).is_err());
        adapter.validate_state(&state[..n]).unwrap();
        adapter.load_state(&state[..n]);
        adapter.resume().unwrap();
    }
    assert_eq!(wlan.receive().unwrap(), Some(frame));
    assert!(wlan.awdl_he_capabilities().is_some());
    let mut tail = [0; 10];
    assert_eq!(bt.read(&mut tail).unwrap(), 10);
    assert_eq!(&tail[4..], &identity(4));
}

#[test]
fn station_forwards_gateway_arp_and_existing_xhci_is_reused() {
    use fyrun_host::net::{GATEWAY_MAC, HostNet, NetConfig};
    let (_hub, addr) = bus("station");
    let peer = Arc::new(WirelessBusPeer::connect(&addr, identity(5)).unwrap());
    let net = HostNet::bind(&NetConfig::default()).unwrap();
    let wlan = HostWlanAdapter::new(peer, Some(net.clone())).unwrap();
    let mut arp = vec![255; 6];
    arp.extend(identity(5));
    arp.extend([8, 6, 0, 1, 8, 0, 6, 4, 0, 1]);
    arp.extend(identity(5));
    arp.extend([10, 0, 2, 15, 0, 0, 0, 0, 0, 0, 10, 0, 2, 2]);
    wlan.send(&arp).unwrap();
    wait(|| {
        wlan.receive()
            .unwrap()
            .is_some_and(|p| p[..6] == identity(5) && p[6..12] == GATEWAY_MAC && p[21] == 2)
    });
    net.shutdown().unwrap();

    let t = Topology::new(
        X86GuestProfile::MacOsQ35.blueprint(1).unwrap(),
        4 << 20,
        None,
    )
    .unwrap();
    let mut m = Machine::new(t, Arc::new(MockHypervisorVm::default()), Boot::Manual).unwrap();
    let hc = m.attach_xhci().unwrap();
    let dev = m
        .attach_wireless(WirelessBusPeer::connect(&addr, identity(6)).unwrap(), None)
        .unwrap();
    assert!(hc.attach_keyboard(BT_PORT).is_err());
    m.close().unwrap();
    // Holding both controller handles must not keep a machine's peer registered.
    let again = WirelessBusPeer::connect(&addr, identity(6)).unwrap();
    drop((again, dev, hc));
}
