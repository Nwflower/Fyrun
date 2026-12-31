use super::*;
use fyrun_devices::wireless::wire;
use fyrun_host::wireless::{WirelessBusHub, WirelessBusPeer};
use fyrun_machine_arm64::platform::{GITS_TRANSLATER_GPA, pci_intx_intid, pci_requester_id};

const BAR: u64 = USB + 0x10000;
const TX: u64 = RAM_BASE + 0x11000;
const RX: u64 = TX + 4096;
const EVENT: u64 = TX + 3 * 4096;
const SLOT_ID: u8 = PciSlot::ReimsWlan as u8;
fn id(n: u8) -> [u8; 6] {
    [2, 0x52, 0x46, 0, 0, n]
}

impl Guest {
    fn peer(address: &IpcAddress, n: u8) -> Self {
        let mut g = Self::new(Arm64MachineBackends {
            wireless: Some(WirelessBusPeer::connect(address, id(n)).unwrap()),
            ..Default::default()
        });
        assert_eq!(g.read(ecam(0x1c, 0, 0)), 0x5248_1234);
        assert_eq!(g.m.read_u8(ecam(0x1c, 0, 0x3d)).unwrap(), 1);
        g.map(PciSlot::ReimsWlan, BAR);
        assert_eq!(g.read(BAR), wire::MAGIC);
        assert_eq!(g.read(BAR + 0x28), 1);
        g.write(GICD_CTLR, 0x32);
        g.write(GICR0_WAKER, 0);
        g.write(GICR0_CTLR, 1);
        g.m.gic().sysreg_write(0, ICC_PMR_EL1, 0xf8).unwrap();
        g.m.gic().sysreg_write(0, ICC_IGRPEN1_EL1, 1).unwrap();
        g
    }
    fn rings(&mut self, msix: bool) {
        if msix {
            let prop = DATA_PA + 0x10000;
            self.put(prop, &[0xa1]);
            self.ptr(GICR0_PROPBASER, prop | 15);
            self.write(ITS_CTLR, 1);
            self.m
                .map_msi_event(pci_requester_id(SLOT_ID, 0), 0x52, 8192, 0)
                .unwrap();
            self.write(BAR + 0x1000, GITS_TRANSLATER_GPA as u32);
            self.write(BAR + 0x1008, 0x52);
            self.write(BAR + 0x100c, 0);
            self.write(ecam(SLOT_ID, 0, 0x40), 0x8000_0000);
        }
        let table = RAM_BASE + 0x10000;
        self.write(table, 1);
        self.write(table + 4, 4);
        for (i, size) in wire::AWDL_MIN.into_iter().enumerate() {
            let p = table + 8 + i as u64 * 16;
            let ring = TX + i as u64 * 4096;
            self.ptr(p, ring);
            self.write(p + 8, 16);
            self.write(p + 12, size);
            for j in 0..16 {
                self.ptr(
                    ring + 128 + j * 16,
                    RAM_BASE + 0x20000 + (i as u64 * 16 + j) * 4096,
                );
            }
        }
        self.write(EVENT + 68, u32::MAX);
        self.write(BAR + 0x40, table as u32);
        self.write(BAR + 0x44, (table >> 32) as u32);
        self.write(BAR + 0x48, 1);
        assert_eq!(self.read(BAR + 0x4c), wire::RUNNING);
    }
    fn send(&mut self, frame: &[u8], index: u32) {
        self.put(RAM_BASE + 0x20000 + u64::from(index) * 4096, frame);
        self.write(TX + 136 + u64::from(index) * 16, frame.len() as u32);
        self.write(TX, index + 1);
        self.write(BAR + 0x50, 1);
    }
}
fn mdns() -> Vec<u8> {
    let mut frame = vec![0x33, 0x33, 0, 0, 0, 0xfb];
    frame.extend(id(1));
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
fn two_peers_ble_airdrop_awdl_mdns_lpi_and_rollback() {
    let addr = address("wireless");
    let _hub = WirelessBusHub::bind(&addr).unwrap();
    let mut a = Guest::peer(&addr, 1);
    let mut b = Guest::peer(&addr, 2);
    for vm in [&mut a, &mut b] {
        assert_eq!(
            vm.enumerate(UsbPorts::BLUETOOTH)[8..12],
            [0x5c, 10, 0xe8, 0x21]
        );
    }
    b.hci(12, &[1, 1]);
    let ack = b.interrupt(0, 6);
    b.complete();
    assert_eq!(b.get(ack, 6), [14, 4, 1, 12, 32, 0]);
    let rx = b.interrupt(1, 38);
    assert_eq!(b.get(rx, 1), [0]);
    let mut beacon = vec![23, 255, 76, 0, 5, 18];
    beacon.extend(0..18);
    let mut ad = vec![24];
    ad.extend(&beacon);
    ad.resize(32, 0);
    a.hci(8, &ad);
    a.hci(10, &[1]);
    let mut expected = vec![62, 36, 2, 1, 0, 0];
    expected.extend(id(1));
    expected.push(24);
    expected.extend(beacon);
    expected.push(214);
    b.complete();
    assert_eq!(b.get(rx, 38), expected);
    a.rings(false);
    b.rings(true);
    wait(|| a.read(EVENT) > 0 && b.read(EVENT) > 0);
    assert_eq!(b.m.gic().pending_irq(0).unwrap(), None);
    let spi = pci_intx_intid(SLOT_ID, 0);
    for base in [0x80, 0x100] {
        a.write(GICD_BASE + base + 4 * u64::from(spi / 32), 1 << (spi % 32));
    }
    let frame = mdns();
    a.send(&frame, 0);
    wait(|| b.read(RX) == 1 && b.m.gic().pending_irq(0).unwrap() == Some(8192));
    assert_eq!(b.read(RX + 136) as usize, frame.len());
    assert_eq!(b.get(RAM_BASE + 0x30000, frame.len()), frame);
    wait(|| a.m.gic().pending_irq(0).unwrap() == Some(spi));
    b.hci(12, &[0, 0]);
    let cpu = b.m.initial_cpu_state();
    let snapshot = b.m.save_vmstate(&cpu).unwrap();
    let ack = b.interrupt(2, 6);
    b.complete();
    assert_eq!(b.get(ack, 6), [14, 4, 1, 12, 32, 0]);
    for marker in [b"HWL1", b"HBT1"] {
        let mut bad = snapshot.clone();
        let idx = bad.windows(4).rposition(|w| w == marker).unwrap();
        bad[idx + 4] ^= 1;
        let err = b.m.restore_vmstate(&bad).unwrap_err();
        assert!(err.to_string().contains("rolled back"), "{err}");
        assert_eq!(b.read(BAR + 0x4c), wire::RUNNING);
    }
    assert_eq!(b.m.restore_vmstate(&snapshot).unwrap(), cpu);
    b.put(ack, &[0; 6]);
    b.interrupt(2, 6);
    wait(|| b.get(ack, 6) == [14, 4, 1, 12, 32, 0]);
    a.send(&frame, 1);
    wait(|| b.read(RX) == 2);
    assert_eq!(b.get(RAM_BASE + 0x31000, frame.len()), frame);
    // An unfenced RWLN resume would observe the old, impossible ring
    // cursor before the sparse snapshot has copied the saved page back.
    use fyrun_machine_arm64::platform::snapshot;
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap()
        .join(".debug")
        .join(format!("arm64-rf-{}.snapshot", std::process::id()));
    snapshot::save_snapshot(&b.m, std::slice::from_ref(&cpu), &path).unwrap();
    b.write(BAR + 0x48, 0);
    b.write(RX + 64, 0x1234);
    let announcements = a.read(EVENT);
    let loaded = snapshot::load_snapshot(&b.m, &path, &[]);
    std::fs::remove_file(path).unwrap();
    assert_eq!(loaded.unwrap(), [cpu]);
    assert_eq!(b.read(RX + 64), 0);
    assert_eq!(b.read(BAR + 0x4c), wire::RUNNING);
    // The hub applies the published subscription asynchronously.
    wait(|| a.read(EVENT) > announcements);
    a.send(&frame, 2);
    wait(|| b.read(RX) == 3);
    assert_eq!(b.get(RAM_BASE + 0x32000, frame.len()), frame);
    a.write(BAR + 0x48, 0);
    wait(|| a.m.gic().pending_irq(0).unwrap().is_none());
    let retained = a.m.devices().xhci.clone();
    drop(a);
    let again = WirelessBusPeer::connect(&addr, id(1)).unwrap();
    drop((again, retained));
}
