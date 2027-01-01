//! Exercise Q35 through ECAM, BARs and guest DMA, including live commit failures.
use crate::common::{recorder, virtio_queue as queue};

use fyrun_devices::{
    PciSlot::{self, VirtioConsole as CON, VirtioFs as FS},
    usb::{UsbAudioDevice, UsbTrackpad},
    virtio::{ConsoleBackend, DEVICE, ISR, LocalDirFsBackend, NetBackend, SendOutcome, TABLE},
};
use fyrun_machine_x86::{Boot, ConsoleConfig, DaxWindow, Machine, Topology, X86GuestProfile};
use fyrun_types::{
    BusAccessResult::{self, Handled},
    Gpa, MmioHandler, VmmError,
};
use std::{
    fs,
    io::Cursor,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
};

const INPUT: u64 = 0x80000;
const OUTPUT: u64 = 0x82000;

fn machine() -> (Machine, Arc<recorder::Recorder>) {
    with_platform(Default::default())
}

fn with_platform(opts: fyrun_machine_x86::PlatformOptions) -> (Machine, Arc<recorder::Recorder>) {
    let t = Topology::new(
        X86GuestProfile::LinuxGpu.blueprint(1).unwrap(),
        4 << 20,
        None,
    )
    .unwrap();
    let hv = Arc::new(recorder::Recorder::default());
    (
        Machine::with_platform(t, hv.clone(), Boot::Manual, opts).unwrap(),
        hv,
    )
}

fn cfg(s: PciSlot) -> u64 {
    0xe000_0000 + ((s as u64) << 15)
}
fn base(s: PciSlot) -> u64 {
    0xc000_0000 + ((s as u64) << 16)
}
fn write(m: &Machine, addr: u64, v: u32) {
    queue::put(m, addr, &v.to_le_bytes());
}
fn read(m: &Machine, addr: u64) -> u32 {
    let mut v = [0; 4];
    assert_eq!(m.bus().mmio_read(Gpa(addr), &mut v), Handled);
    u32::from_le_bytes(v)
}
fn map(m: &Machine, slot: PciSlot) {
    write(m, cfg(slot) + 16, base(slot) as u32);
    write(m, cfg(slot) + 4, 6);
}
fn dma(m: &Machine, addr: u64, bytes: &[u8]) {
    m.memory().write_gpa(Gpa(addr), bytes).unwrap();
}
fn bytes<const N: usize>(m: &Machine, addr: u64) -> [u8; N] {
    let mut b = [0; N];
    m.memory().read_gpa(Gpa(addr), &mut b).unwrap();
    b
}
fn save(m: &mut Machine) -> Vec<u8> {
    let mut image = Cursor::new(vec![]);
    m.save(&mut image).unwrap();
    image.into_inner()
}

fn chain(m: &Machine, slot: PciSlot, q: u16, input: &[u8], cap: u32) -> Vec<u8> {
    let d = queue::desc(slot) + u64::from(q) * 4096;
    let out = [OUTPUT as u32, 0, cap, 2];
    if input.is_empty() {
        dma(m, d, out.map(u32::to_le_bytes).as_flattened());
    } else {
        dma(m, INPUT, input);
        let first = [
            INPUT as u32,
            0,
            input.len() as u32,
            if cap > 0 { 0x10001 } else { 0 },
        ];
        dma(m, d, first.map(u32::to_le_bytes).as_flattened());
        dma(m, d + 16, out.map(u32::to_le_bytes).as_flattened());
    }
    let idx = m.memory().load_u16_atomic(Gpa(d + 0x802)).unwrap();
    queue::submit(m, slot, q, &[0]);
    let len = u32::from_le_bytes(bytes(m, d + 0x808 + 8 * u64::from(idx % 8)));
    assert!(len <= cap);
    let mut output = vec![0; len as usize];
    m.memory().read_gpa(Gpa(OUTPUT), &mut output).unwrap();
    output
}
fn fuse(m: &Machine, op: u32, ino: u64, body: &[u8]) -> Vec<u8> {
    let mut request = (40 + body.len() as u32).to_le_bytes().to_vec();
    request.extend(op.to_le_bytes());
    request.extend(99u64.to_le_bytes());
    request.extend(ino.to_le_bytes());
    request.resize(40, 0);
    request.extend(body);
    let r = chain(m, FS, 1, &request, 4096);
    assert_eq!(r[..4], (r.len() as u32).to_le_bytes());
    assert_eq!(r[4..8], [0; 4], "FUSE opcode {op}");
    assert_eq!(r[8..16], 99u64.to_le_bytes());
    r[16..].to_vec()
}

struct Export(PathBuf);
impl Export {
    fn new(name: &str) -> Self {
        let dir = PathBuf::from("../../.debug/tmp");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("wave-d-{name}-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Export {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[derive(Default)]
struct Terminal(Mutex<Vec<(u32, Vec<u8>)>>);
impl ConsoleBackend for Terminal {
    fn send(&self, port: u32, data: &[u8]) -> Result<SendOutcome, VmmError> {
        self.0.lock().unwrap().push((port, data.to_vec()));
        Ok(SendOutcome::Sent)
    }
}

#[test]
fn pci_fuse_handles_and_multiport_survive_restore() {
    let dir = Export::new("fuse");
    let (mut m, hv) = machine();
    assert_eq!((FS as u8, CON as u8), (0x13, 0x14));
    for slot in [FS, CON] {
        assert_eq!(read(&m, cfg(slot)), u32::MAX);
    }
    let terminal = Arc::new(Terminal::default());
    let console = m
        .attach_virtio_console(
            terminal.clone(),
            ConsoleConfig {
                max_ports: 2,
                ..Default::default()
            },
        )
        .unwrap();
    m.attach_virtio_fs_dir("share", &dir.0, false).unwrap();
    assert!(m.attach_virtio_fs_dir("dup", &dir.0, true).is_err());
    for (slot, id) in [(FS, 0x105a_1af4), (CON, 0x1043_1af4)] {
        assert_eq!(read(&m, cfg(slot)), id);
        write(&m, cfg(slot) + 16, u32::MAX);
        assert_eq!(read(&m, cfg(slot) + 16), 0xffff8000);
    }
    queue::setup(&m, FS, 0, 2);
    queue::setup(&m, CON, 3, 6);
    assert_eq!(read(&m, base(FS) + DEVICE), u32::from_le_bytes(*b"shar"));
    write(&m, base(FS) + TABLE, 0xfee00000);
    write(&m, base(FS) + TABLE + 8, 0x63);
    write(&m, base(FS) + TABLE + 12, 0);
    queue::put(&m, base(FS) + 26, &0u16.to_le_bytes());
    queue::put(&m, cfg(FS) + 0x42, &0x8000u16.to_le_bytes());
    let init = [7u32, 38, 65536, u32::MAX].map(u32::to_le_bytes);
    assert_eq!(
        fuse(&m, 26, 0, init.as_flattened())[..8],
        [7, 0, 0, 0, 31, 0, 0, 0]
    );
    assert_eq!(hv.msgs.lock().unwrap().last().unwrap().data, 0x63);
    let mut create = [2u32, 0o644, 0, 0]
        .map(u32::to_le_bytes)
        .as_flattened()
        .to_vec();
    create.extend(b"item\0");
    let file = fuse(&m, 35, 1, &create);
    let ino = u64::from_le_bytes(file[..8].try_into().unwrap());
    assert_eq!(fuse(&m, 1, 1, b"item\0")[..8], ino.to_le_bytes());
    let mut rw = [0; 40];
    rw[..8].copy_from_slice(&file[128..136]);
    rw[16] = 5;
    assert_eq!(
        fuse(&m, 16, ino, &[rw.as_slice(), b"hello"].concat()),
        [5, 0, 0, 0, 0, 0, 0, 0]
    );
    assert_eq!(fs::read(dir.0.join("item")).unwrap(), b"hello");
    console.console_add_port(1, "agent").unwrap();
    for (port, event) in [(0, 0), (1, 3), (1, 6)] {
        chain(&m, CON, 3, &[port, 0, 0, 0, event, 0, 1, 0], 0);
    }
    chain(&m, CON, 5, b"guest", 0);
    assert_eq!(*terminal.0.lock().unwrap(), [(1, b"guest".to_vec())]);
    let mut isr = [0];
    assert_eq!(m.bus().mmio_read(Gpa(base(CON) + ISR), &mut isr), Handled);
    assert_eq!(isr, [1]);
    assert_eq!(console.console_write(1, b"host").unwrap(), 4);
    let image = save(&mut m);
    assert_eq!(chain(&m, CON, 4, &[], 64), b"host");
    m.restore(&mut Cursor::new(image)).unwrap();
    assert_eq!(chain(&m, CON, 4, &[], 64), b"host");
    assert_eq!(fuse(&m, 15, ino, &rw), b"hello");
}

#[derive(Default)]
struct ResumeFault(AtomicBool);
impl NetBackend for ResumeFault {
    fn link_up(&self) -> Result<bool, VmmError> {
        Ok(true)
    }
    fn set_mac(&self, _: [u8; 6]) -> Result<(), VmmError> {
        if self.0.swap(false, Ordering::SeqCst) {
            return Err(VmmError::Device("resume injection".into()));
        }
        Ok(())
    }
    fn send(&self, _: &[u8]) -> Result<SendOutcome, VmmError> {
        Ok(SendOutcome::Sent)
    }
    fn receive(&self) -> Result<Option<Vec<u8>>, VmmError> {
        Ok(None)
    }
}

#[test]
fn net_mac_via_ecam_window_and_bar_before_negotiation() {
    use fyrun_devices::PciSlot::VirtioNet as NET;
    let (mut m, _) = machine();
    let mac = [0x52, 0x54, 0, 0x3c, 0xce, 0x59];
    m.attach_virtio_net(Arc::new(ResumeFault::default()), mac)
        .unwrap();
    let pci = cfg(NET);
    assert_eq!(read(&m, pci + 0x8c), DEVICE as u32);
    assert_eq!(read(&m, pci + 0x90), 17);
    // PCI_CFG reaches the device before BAR memory decoding is enabled.
    for (i, byte) in mac.iter().enumerate() {
        write(&m, pci + 0x9c, DEVICE as u32 + i as u32);
        write(&m, pci + 0xa0, 1);
        assert_eq!(read(&m, pci + 0xa4), u32::from(*byte));
    }
    write(&m, pci + 0x9c, DEVICE as u32);
    write(&m, pci + 0xa0, 4);
    let mut word = [0; 2];
    assert_eq!(m.bus().mmio_read(Gpa(pci + 0xa6), &mut word), Handled);
    assert_eq!(word, mac[2..4]);
    let addr = base(NET) + DEVICE;
    assert_eq!(
        m.bus().mmio_read(Gpa(addr), &mut [0]),
        BusAccessResult::Unmapped
    );
    map(&m, NET);
    assert_ne!(read(&m, base(NET) + 4) & (1 << 5), 0);
    queue::put(&m, base(NET) + 20, &[0]);
    let mut config = mac.to_vec();
    config.extend([1, 0, 1, 0, 0xdc, 5]);
    config.extend([0xff; 5]);
    for n in [1, 2, 4, 8] {
        for (i, expected) in config.windows(n).enumerate() {
            let mut bytes = [0; 8];
            assert_eq!(
                m.bus().mmio_read(Gpa(addr + i as u64), &mut bytes[..n]),
                Handled,
                "offset {i}, width {n}"
            );
            assert_eq!(&bytes[..n], expected);
        }
    }
    assert_eq!(
        m.bus().mmio_read(Gpa(addr + 14), &mut [0; 4]),
        BusAccessResult::Fault
    );
}

#[test]
fn q35_offloaded_syn_reaches_nat_loopback_with_valid_checksum() {
    use fyrun_devices::PciSlot::VirtioNet as NET;
    use fyrun_host::net::{GATEWAY_MAC, HostNet, NetConfig};
    use std::net::{Ipv4Addr, TcpListener};
    use std::time::{Duration, Instant};
    let (mut m, _) = machine();
    let mac = [0x52, 0x54, 0, 0x3c, 0xce, 0x59];
    let host = HostNet::bind(&NetConfig {
        guest_mac: mac,
        ..Default::default()
    })
    .unwrap();
    m.attach_host_net(host.clone(), mac).unwrap();
    queue::setup(&m, NET, 1 | (1 << 5) | (1 << 11) | (1 << 12), 2);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    // NEEDS_CSUM, no GSO, TCP at 34, checksum at TCP+16. The preloaded
    // pseudo-header sum covers 10.0.2.15 -> 10.0.2.2, protocol 6, 24 bytes.
    let mut tx = vec![1, 0, 0, 0, 0, 0, 34, 0, 16, 0, 0, 0];
    tx.extend(GATEWAY_MAC);
    tx.extend(mac);
    tx.extend([8, 0, 0x45, 0, 0, 44, 0, 1, 0x40, 0, 64, 6, 0x22, 0xbb]);
    tx.extend([10, 0, 2, 15, 10, 0, 2, 2, 0xc0, 1]);
    tx.extend(port.to_be_bytes());
    tx.extend([
        0, 0, 0, 100, 0, 0, 0, 0, 0x60, 2, 0x80, 0, 0x18, 0x2f, 0, 0, 2, 4, 5, 0xb4,
    ]);
    chain(&m, NET, 1, &tx, 0);
    let start = Instant::now();
    let frame = loop {
        if let Some(frame) = host.receive_frame().unwrap() {
            break frame;
        }
        assert!(
            start.elapsed() < Duration::from_secs(4),
            "{:?}",
            host.take_error()
        );
        std::thread::sleep(Duration::from_millis(1));
    };
    assert_eq!(&frame[..6], &mac);
    assert_eq!(&frame[34..36], &port.to_be_bytes());
    assert_eq!(frame[47] & 0x16, 0x12); // SYN+ACK, no RST
    listener.set_nonblocking(true).unwrap();
    listener.accept().unwrap();
}

#[derive(Default)]
struct Page(AtomicU32);
impl MmioHandler for Page {
    fn mmio_read(&self, off: u64, data: &mut [u8]) -> BusAccessResult {
        if off != 0 || data.len() != 4 {
            return BusAccessResult::Fault;
        }
        data.copy_from_slice(&self.0.load(Ordering::SeqCst).to_le_bytes());
        Handled
    }
    fn mmio_write(&self, off: u64, data: &[u8]) -> BusAccessResult {
        if off != 0 || data.len() != 4 {
            return BusAccessResult::Fault;
        }
        self.0.store(
            u32::from_le_bytes(data.try_into().unwrap()),
            Ordering::SeqCst,
        );
        Handled
    }
}

#[test]
fn bar4_conflict_corruption_and_late_resume_rollback() {
    let root = Export::new("bar");
    let (mut m, _) = with_platform(fyrun_machine_x86::PlatformOptions {
        mmio64: Some(fyrun_devices::pc::Window {
            base: 1 << 32,
            size: 1 << 30,
        }),
        ..Default::default()
    });
    let nic = Arc::new(ResumeFault::default());
    m.attach_virtio_net(nic.clone(), [2, 0, 0, 0, 0, 1])
        .unwrap();
    let fs = m
        .attach_virtio_fs(
            "mapped",
            LocalDirFsBackend::new(&root.0, true).unwrap(),
            2,
            Some(DaxWindow {
                size: 4096,
                mapping: Arc::new(Page::default()),
            }),
        )
        .unwrap();
    let console = m
        .attach_virtio_console(Arc::new(Terminal::default()), ConsoleConfig::default())
        .unwrap();
    let hc = m.attach_usb_audio(UsbAudioDevice::default()).unwrap();
    m.attach_usb_trackpad(UsbTrackpad::default()).unwrap();
    hc.touch(fyrun_machine_x86::USB_TRACKPAD_PORT, &[], true)
        .unwrap();
    map(&m, CON);
    let c = cfg(FS);
    write(&m, c + 16, base(FS) as u32);
    write(&m, c + 32, base(CON) as u32);
    assert_eq!(
        m.bus().mmio_write(Gpa(c + 4), &6u32.to_le_bytes()),
        BusAccessResult::Fault
    );
    assert_eq!(read(&m, c + 4) & 2, 0);
    assert_eq!(
        m.bus().mmio_read(Gpa(base(FS)), &mut [0; 4]),
        BusAccessResult::Unmapped
    );
    let (a, b) = (0x1_0000_0000u64, 0xd001_0000u64);
    write(&m, c + 32, a as u32);
    write(&m, c + 36, (a >> 32) as u32);
    write(&m, c + 4, 6);
    write(&m, a, 0xfeed);
    for (off, mask) in [(32, 0xfffff00c), (36, u32::MAX)] {
        write(&m, c + off, u32::MAX);
        assert_eq!(read(&m, c + off), mask);
    }
    let good = save(&mut m);
    write(&m, c + 36, 0);
    write(&m, c + 32, b as u32);
    console.console_resize(101, 30).unwrap();
    dma(&m, INPUT, b"live");
    for magic in [
        b"XHC1".as_slice(),
        b"RVIO\x01\0\0\0\x13",
        b"RVIO\x01\0\0\0\x14",
    ] {
        let mut bad = good.clone();
        let start = bad.windows(magic.len()).position(|s| s == magic).unwrap();
        bad[start + 14] ^= 1;
        assert!(m.restore(&mut Cursor::new(bad)).is_err());
        assert_eq!(read(&m, b), 0xfeed);
        assert_eq!(bytes::<4>(&m, INPUT), *b"live");
    }
    // Reach the custom backend's private decoder with a valid RVIO checksum
    // but a bogus nonzero handle count at the end of an empty export.
    let mut bad = good.clone();
    let start = bad
        .windows(9)
        .position(|s| s == b"RVIO\x01\0\0\0\x13")
        .unwrap();
    let size = u64::from_le_bytes(bad[start - 9..start - 1].try_into().unwrap());
    let end = start + size as usize - 1;
    bad[end - 8] = 1;
    let sum = bad[start..end - 4].iter().fold(2166136261u32, |a, byte| {
        (a ^ u32::from(*byte)).wrapping_mul(16777619)
    });
    bad[end - 4..end].copy_from_slice(&sum.to_le_bytes());
    assert!(m.restore(&mut Cursor::new(bad)).is_err());
    assert_eq!(read(&m, b), 0xfeed);
    assert_eq!(read(&m, base(CON) + DEVICE), 30 << 16 | 101);
    nic.0.store(true, Ordering::SeqCst);
    let err = m.restore(&mut Cursor::new(&good)).unwrap_err();
    assert!(err.to_string().contains("resume injection"), "{err}");
    assert_eq!(read(&m, b), 0xfeed);
    assert_eq!(bytes::<4>(&m, INPUT), *b"live");
    assert_eq!(read(&m, base(CON) + DEVICE), 30 << 16 | 101);
    m.restore(&mut Cursor::new(good)).unwrap();
    assert_eq!(fs.bar4_gpa().unwrap(), Some(a));
    assert_eq!(read(&m, c + 32), 0xfffff00c);
    assert_eq!(read(&m, a), 0xfeed);
    assert_eq!(read(&m, base(CON) + DEVICE), 25 << 16 | 80);
    assert_eq!(bytes::<4>(&m, INPUT), [0; 4]);
}

#[test]
fn switch_delivers_ipv6_link_local_and_mdns_between_q35_guests() {
    crate::common::q35_devices::net::switch_delivers_ipv6_link_local_and_mdns_between_q35_guests();
}

#[test]
fn invalid_bridge_never_falls_back_to_nat() {
    crate::common::q35_devices::net::invalid_bridge_never_falls_back_to_nat();
}

#[test]
fn enumerate_pcm_hid_and_ipc_cable_on_one_controller() {
    crate::common::q35_devices::usb::enumerate_pcm_hid_and_ipc_cable_on_one_controller();
}

#[test]
fn audio_class_or_port_changes_must_be_reversible() {
    crate::common::q35_devices::usb::audio_class_or_port_changes_must_be_reversible();
}

#[test]
fn failed_first_hotplug_keeps_pci_slot_free() {
    crate::common::q35_devices::usb::failed_first_hotplug_keeps_pci_slot_free();
}

#[test]
fn adapter_preserves_endpoint_direction_speeds_and_errors() {
    crate::common::q35_devices::usb::adapter_preserves_endpoint_direction_speeds_and_errors();
}
