#![deny(unsafe_code)]

mod support;
use std::{fs, path::PathBuf};
use support::nvme as nvme_support;
use support::usb as usb_support;
use support::virtio as virtio_support;
use virtio_support::*;

fn restore(d: &VirtioPci) {
    d.quiesce().unwrap();
    let mut bytes = vec![];
    d.save_to(&mut bytes).unwrap();
    d.load_from(1, &mut bytes.as_slice()).unwrap();
    d.resume().unwrap();
}

#[test]
fn combined_status_terminal_failure_and_large_indirect_table() {
    let n = Arc::new(Nic::default());
    let g = Guest::net(n.clone());
    let d = &g.d;
    d.config_write(4, 2, 6).unwrap();
    write(d, 20, 1, 3);
    for invalid in [1, 2, 7, 11, 15, 67] {
        write(d, 20, 1, invalid);
        assert_eq!(read(d, 20, 1), 3);
    }
    write(d, 20, 1, 131);
    write(d, 20, 1, 3);
    assert_eq!(read(d, 20, 1), 131);
    write(d, 20, 1, 0);
    write(d, 20, 1, 128);
    assert_eq!(read(d, 20, 1), 128);
    write(d, 20, 1, 0);
    setup(d, VERSION_1 | INDIRECT_DESC);
    g.desc(base(1), 0x10000, 4096 * 16, 4, 0);
    for i in 0..10u16 {
        let last = i == 9;
        let slot = if last { 4095 } else { i };
        g.desc(
            0x10000 + 16 * u64::from(slot),
            0x9000,
            8,
            u16::from(!last),
            if i == 8 { 4095 } else { i + 1 },
        );
    }
    g.post(1, 0);
    g.kick(1);
    assert_eq!(n.tx.lock().unwrap()[0].len(), 68);
    assert_eq!(g.idx(used(1)), 1);
}

#[test]
fn apple_net_and_gso_retry_above_u16() {
    let n = Arc::new(Nic::default());
    let g = Guest::new(|m, i| {
        VirtioPci::net_with_profile(m, i, 19, n.clone(), MAC, NetProfile::Vmapple).unwrap()
    });
    let controls = (1 << 17) | (1 << 18) | (1 << 23) | 4;
    assert_eq!(
        Guest::net(n.clone()).d.offered_features() ^ g.d.offered_features(),
        controls
    );
    g.start();
    assert_eq!(read(&g.d, 18, 2), 2);
    // 66 bytes Ethernet + IPv4 + TCP with options. MSS 1024 forces a
    // retry at exactly 65536 bytes with one payload byte left.
    let mut packet = vec![0; 12 + 66 + 65537];
    packet[..12].copy_from_slice(&[1, 1, 66, 0, 0, 4, 34, 0, 16, 0, 0, 0]);
    let frame = &mut packet[12..];
    frame[12] = 8;
    frame[14] = 0x45;
    frame[23] = 6;
    frame[46] = 0x80;
    frame[66..].fill(0x5a);
    g.put(0x10000, &packet);
    g.desc(base(1), 0x10000, packet.len() as u32, 0, 0);
    g.post(1, 0);
    g.kick(1);
    assert_eq!(g.idx(used(1)), 0);
    assert_eq!(n.tx.lock().unwrap().len(), 64);
    restore(&g.d);
    g.d.poll().unwrap();
    let tx = n.tx.lock().unwrap();
    assert_eq!(tx.len(), 65);
    assert_eq!(&tx[64][38..42], &65536u32.to_be_bytes());
    assert_eq!(&tx[64][66..], &[0x5a]);
    assert_eq!(g.idx(used(1)), 1);
    assert_eq!(read(&g.d, 20, 1), 15);
    // Cross-profile NIC snapshot restore must report network config mismatch.
    let mut snap_apple = vec![];
    g.d.quiesce().unwrap();
    g.d.save_to(&mut snap_apple).unwrap();
    g.d.resume().unwrap();
    let std_nic = Guest::net(n.clone());
    std_nic.d.quiesce().unwrap();
    let err = std_nic
        .d
        .load_from(1, &mut snap_apple.as_slice())
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("network device configuration mismatch"),
        "{err}"
    );
    let mut snap_std = vec![];
    std_nic.d.save_to(&mut snap_std).unwrap();
    std_nic.d.resume().unwrap();
    g.d.quiesce().unwrap();
    let err = g.d.load_from(1, &mut snap_std.as_slice()).unwrap_err();
    assert!(
        err.to_string()
            .contains("network device configuration mismatch"),
        "{err}"
    );
    g.d.resume().unwrap();
}

struct Export(PathBuf);
impl Export {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../.debug")
            .join(format!(
                "p0-export-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, SeqCst)
            ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }
    fn guest(&self, limit: usize) -> Guest {
        let fs = LocalDirFsBackend::new(&self.0, false)
            .unwrap()
            .with_node_limit(limit)
            .unwrap();
        Guest::new(|m, i| VirtioPci::fs(m, i, 19, fs, "share", 31, Some(4096)).unwrap())
    }
}
impl Drop for Export {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn qword(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes[..8].try_into().unwrap())
}
fn fuse(g: &Guest, op: u32, node: u64, body: &[u8], errno: i32) -> Vec<u8> {
    let mut req = words(&[40 + body.len() as u32, op, 123, 0]);
    req.extend(node.to_le_bytes());
    req.extend(words(&[501, 20, 1, 0]));
    req.extend(body);
    if op == 2 {
        return g.submit(0, &req, 0);
    }
    let r = g.submit(1, &req, 4096);
    assert_eq!(&r[4..8], &(-errno).to_le_bytes(), "opcode {op}");
    assert_eq!(qword(&r[8..]), 123);
    r[16..].to_vec()
}

#[test]
fn fuse_negotiation_and_33rd_vector_pending_across_restore() {
    let root = Export::new();
    let g = root.guest(65536);
    g.start();
    let d = &g.d;
    assert_eq!(d.config_read(0x42, 2).unwrap(), 32);
    write(d, 22, 2, 1);
    write(d, 26, 2, 33);
    assert_eq!(read(d, 26, 2), 65535);
    write(d, 26, 2, 32);
    let row = TABLE + 32 * 16;
    write(d, row, 8, 0xfee00000);
    write(d, row + 8, 4, 0x42);
    write(d, row + 12, 4, 1);
    d.config_write(0x42, 2, 0x8000).unwrap();
    fuse(&g, 26, 0, &words(&[7, 11, 0, 0]), 71);
    for minor in [12, 22, 23, 27, 31, 38] {
        let reply = fuse(&g, 26, 0, &words(&[7, minor, 0, u32::MAX]), 0);
        assert_eq!(reply.len(), if minor < 23 { 24 } else { 64 });
        assert_eq!(&reply[..8], words(&[7, minor.min(31)]));
        assert_eq!(read(d, PBA, 8), 1 << 32);
        restore(d);
    }
    write(d, row + 12, 4, 0);
    assert_eq!(g.irq.msgs.lock().unwrap()[0].data, 0x42);
    assert_eq!(read(d, PBA, 8), 0);
}

#[test]
fn fuse_local_posix_links_setattr_and_error_recovery() {
    let root = Export::new();
    let g = root.guest(65536);
    g.start();
    fuse(&g, 26, 0, &words(&[7, 27, 0, u32::MAX]), 0);
    let mut create = words(&[2, 0o6750, 0, 0]);
    create.extend(b"data\0");
    let entry = fuse(&g, 35, 1, &create, 0);
    let ino = qword(&entry);
    let fh = qword(&entry[128..]);
    for (offset, len) in [(0, (16 << 20) + 1), (17 << 20, 1)] {
        let mut request = fh.to_le_bytes().to_vec();
        request.extend(words(&[offset, 0, len, 0, 0, 0]));
        fuse(&g, 43, ino, &request, 95);
        assert_eq!(fs::metadata(root.0.join("data")).unwrap().len(), 0);
    }
    let mut set = words(&[0xc0f]);
    set.resize(88, 0);
    set[16] = 10;
    set[48] = 12;
    set[68..72].copy_from_slice(&0o106750u32.to_le_bytes());
    set[76..84].copy_from_slice(&words(&[501, 20]));
    let a = fuse(&g, 4, ino, &set, 0);
    assert_eq!(&a[76..92], &words(&[0o100750, 1, 501, 20]));
    assert_eq!(qword(&a[56..]), 12);
    fuse(&g, 34, ino, &words(&[7, 0]), 0);
    let mut allocate = fh.to_le_bytes().to_vec();
    allocate.extend(words(&[0, 0, 8192, 0, 0, 0]));
    fuse(&g, 43, ino, &allocate, 0);
    allocate[24] = 2;
    fuse(&g, 43, ino, &allocate, 95);
    let mut seek = fh.to_le_bytes().to_vec();
    seek.extend(words(&[10, 0, 4, 0]));
    assert_eq!(qword(&fuse(&g, 46, ino, &seek, 0)), 8192);
    seek[16] = 3;
    assert_eq!(qword(&fuse(&g, 46, ino, &seek, 0)), 10);
    for bad in ["../other", "/absolute", "a/../../outside"] {
        fuse(&g, 6, 1, format!("bad\0{bad}\0").as_bytes(), 13);
    }
    let outside = root.0.parent().unwrap().canonicalize().unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(outside, root.0.join("escape")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside, root.0.join("escape")).unwrap();
    fuse(&g, 6, 1, b"nested\0escape/file\0", 13);
    assert!(!root.0.join("nested").is_symlink());
    let sym = qword(&fuse(&g, 6, 1, b"sym\0data\0", 0));
    assert_eq!(fuse(&g, 5, sym, &[], 0), b"data");
    fuse(&g, 14, sym, &[0; 8], 13);
    let mut link = ino.to_le_bytes().to_vec();
    link.extend(b"alias\0");
    let alias = fuse(&g, 13, 1, &link, 0);
    assert_eq!(qword(&alias), ino);
    assert_eq!(&alias[104..108], &2u32.to_le_bytes());
    restore(&g.d);
    fuse(&g, 10, 1, b"data\0", 0);
    assert_eq!(qword(&fuse(&g, 1, 1, b"alias\0", 0)), ino);
    assert_eq!(&fuse(&g, 3, ino, &[0; 16], 0)[84..92], words(&[501, 20]));
    for (op, errno) in [
        (21, 95),
        (22, 61),
        (23, 95),
        (24, 95),
        (48, 95),
        (49, 95),
        (37, 38),
        (39, 38),
        (47, 38),
    ] {
        fuse(&g, op, ino, &[], errno);
    }
    assert_eq!(read(&g.d, 20, 1), 15);
    #[cfg(unix)]
    {
        fs::write(root.0.join("a:b\\c."), b"posix").unwrap();
        fuse(&g, 1, 1, b"a:b\\c.\0", 0);
    }
}

#[test]
fn fuse_enomem_until_forget() {
    let root = Export::new();
    for name in ["a", "b"] {
        fs::write(root.0.join(name), []).unwrap();
    }
    let g = root.guest(2);
    g.start();
    fuse(&g, 26, 0, &words(&[7, 27, 0, 0]), 0);
    let ino = qword(&fuse(&g, 1, 1, b"a\0", 0));
    fuse(&g, 1, 1, b"b\0", 12);
    assert_eq!(read(&g.d, 20, 1), 15);
    fuse(&g, 2, ino, &1u64.to_le_bytes(), 0);
    fuse(&g, 1, 1, b"b\0", 0);
}

#[test]
fn firmware_log_temperature_and_shutdown_drain() {
    use nvme_support::*;
    let mut g = Guest::new(false, false);
    g.run(0, cmd(6, 0, 0x8000, 1, 0), 0);
    let revision = g.bytes(0x8040, 8);
    assert_eq!(g.bytes(0x8104, 1), [3]);
    g.run(0, cmd(2, u32::MAX, 0x8000, 3 | (127 << 16), 0xabcd0000), 0);
    assert_eq!(g.bytes(0x8000, 1), [1]);
    assert_eq!(g.bytes(0x8008, 8), revision);
    g.create(1, 0);
    g.submit(1, cmd(0, 1, 0, 0, 0));
    g.submit(0, cmd(2, u32::MAX, 0x8000, 2 | (127 << 16), 0));
    assert_eq!(g.bytes(0x8001, 2), 308u16.to_le_bytes());
    g.write(0x14, CC | (1 << 14));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while g.read(0x1c) == 5 && std::time::Instant::now() < deadline {
        std::thread::yield_now();
    }
    assert_eq!(g.read(0x1c), 9);
    g.reap(0, 0);
    g.reap(1, 0);
    g.write(0x14, CC);
    assert_eq!(g.read(0x1c), 1);
}

#[test]
fn endpoint_recovery_tsp_and_conditional_interrupters() {
    use usb_support::*;
    let (hc, f) = new();
    let h = Arc::into_inner(hc)
        .unwrap()
        .with_conditional_intr_mapping(true);
    let log = Arc::new(Mutex::new(vec![]));
    h.attach_backend(
        8,
        Box::new(Mock {
            speed: UsbSpeed::Full,
            reply: Err(UsbError::Stall),
            log: log.clone(),
        }),
    )
    .unwrap();
    enumerate(&h, &f);
    write(&h, INTR, 3);
    ptr(&h, INTR + 24, EVENTS + 48 + 8);
    write(&h, INTR + 4, 0xffff0001);
    f.trb(EP1, DATA, 8 | (2 << 22), kind(1) | IOC);
    write(&h, DB + 4, 3);
    assert_eq!(f.cc(3), 6);
    assert_eq!(read(&h, INTR), 3);
    assert_eq!(f.dword(OUT + 96) & 7, 2);
    let before = log.lock().unwrap().len();
    let command = |i: u64, k, flags, p, cc, state| {
        f.trb(CMD + i * 16, p, 0, kind(k) | DCI | SLOT | flags);
        write(&h, DB, 0);
        assert_eq!(f.cc(i + 1), cc);
        assert_eq!(f.dword(OUT + 96) & 7, state);
    };
    command(3, 15, 0, 0, 1, 2);
    command(4, 16, 0, EP1 + 65, 19, 2);
    command(5, 14, 512, 0, 1, 3);
    assert_eq!(log.lock().unwrap().len(), before);
    assert_eq!(f.qword(OUT + 104), EP1 + 1);
    command(6, 15, 0, 0, 1, 3);
    command(7, 14, 0, 0, 1, 3);
    assert_eq!(log.lock().unwrap().len(), before + 1);
    command(8, 16, 0, EP1 + 65, 1, 3);
    assert_eq!(f.qword(OUT + 104), EP1 + 65);
    f.trb(EP1 + 64, 0, 0, kind(8) | IOC);
    write(&h, DB + 4, 3);
    assert_eq!(f.dword(OUT + 96) & 7, 1);
    f.trb(CMD + 144, 0, 0, kind(15) | DCI | SLOT);
    write(&h, DB, 0);
    assert_eq!(f.dword(OUT + 96) & 7, 3);
}

#[test]
fn uac2_volume_rounding_silence_and_endpoint_clear() {
    use usb_support::*;
    let mut a = UsbAudioDevice::new(AudioClass::Uac2, None, None).unwrap();
    a.control([0, 9, 1, 0, 0, 0, 0, 0], &mut []).unwrap();
    for (value, want) in [
        (i16::MIN, i16::MIN),
        (-129, -256),
        (-1, 0),
        (-24576, -24576),
    ] {
        assert_eq!(
            a.control([0x21, 1, 0, 2, 0, 2, 2, 0], &mut value.to_le_bytes()),
            Ok(2)
        );
        let mut bytes = [0; 2];
        a.control([0xa1, 1, 0, 2, 0, 2, 2, 0], &mut bytes).unwrap();
        assert_eq!(i16::from_le_bytes(bytes), want);
    }
    for ep in [0, 1, 0x82] {
        assert_eq!(a.control([2, 1, 0, 0, ep, 0, 0, 0], &mut []), Ok(0));
    }
    assert_eq!(
        a.control([0x21, 1, 0, 2, 0, 2, 2, 0], &mut [1, 0]),
        Err(UsbError::Stall)
    );
}

#[test]
fn trackpad_feature_round_trip_and_apple_identity() {
    use usb_support::*;
    let mut t = UsbTrackpad::apple_mt2();
    t.reset().unwrap();
    let mut id = [0; 18];
    t.control([0x80, 6, 0, 1, 0, 0, 18, 0], &mut id).unwrap();
    assert_eq!(&id[8..12], &[0xac, 5, 0x65, 2]);
    t.control([0, 9, 1, 0, 0, 0, 0, 0], &mut []).unwrap();
    for (id, v) in [(0x52, 3), (0x57, 0), (0x58, 0)] {
        assert_eq!(t.control([0x21, 9, id, 3, 0, 0, 2, 0], &mut [id, v]), Ok(2));
        let mut report = [0; 2];
        assert_eq!(t.control([0xa1, 1, id, 3, 0, 0, 2, 0], &mut report), Ok(2));
        assert_eq!(report, [id, v]);
    }
    assert_eq!(
        t.control([0x21, 9, 0x57, 3, 0, 0, 2, 0], &mut [0x58, 1]),
        Err(UsbError::Stall)
    );
    t.touch(
        &[TouchContact {
            id: 1,
            x: 2,
            y: 3,
            tip: true,
            confidence: true,
        }],
        true,
    )
    .unwrap();
    assert_eq!((t.report()[31], t.report()[34]), (0, 0));
    assert_eq!(t.interrupt(0x81, &mut [0; 35]), Err(UsbError::Nak));
    for (id, v) in [(0x52, 0), (0x57, 1), (0x58, 1)] {
        t.control([0x21, 9, id, 3, 0, 0, 2, 0], &mut [id, v])
            .unwrap();
    }
    for (x, dx) in [(100, 0), (110, 10)] {
        t.touch(
            &[TouchContact {
                id: 1,
                x,
                y: 1,
                tip: true,
                confidence: true,
            }],
            true,
        )
        .unwrap();
        let mut out = [0; 4];
        assert_eq!(t.interrupt(0x81, &mut out), Ok(4));
        assert_eq!(out, [3, 1, dx, 0]);
    }
}

#[test]
fn apple_rtc_smp_optional_smc_and_ioapic() {
    use fyrun_devices::pc::{
        PlatformConfig, build_apple_firmware_tables,
        smbios::{AppleModel, AppleProfile},
    };
    let mut c = PlatformConfig {
        smc_present: false,
        ..Default::default()
    };
    c.cpu.cores = 8;
    c.cpu.apic_limit = 16;
    let profile = AppleProfile::new(AppleModel::MacPro7_1, 1);
    let fw = build_apple_firmware_tables(&c, &profile).unwrap();
    let t = fw.catalog.file("etc/acpi/tables").unwrap();
    let pos = |s: &[u8]| t.windows(s.len()).position(|b| b == s).unwrap();
    let count = |s: &[u8]| t.windows(s.len()).filter(|b| *b == s).count();
    assert_eq!(count(b"SMC_"), 0);
    assert_eq!(count(b"RTC_\x08_HID\x0dPNP0B00\0"), 1);
    assert_eq!(count(&[0x47, 1, 0x70, 0, 0x70, 0, 1, 2]), 1);
    assert_eq!(t[pos(b"FACP") + 108], 0x32);
    assert_eq!(t[pos(b"APIC") + 44 + 16 * 8 + 2], 0);
    assert_eq!(count(b"ACPI0007"), 16);
    assert_eq!(count(b"plugin-type"), 1);
    assert_eq!(count(b"CP0F\x0f\0\0\0\0\0\x08_HID"), 1);
}

#[test]
fn set_dequeue_recovers_error_endpoint_after_restore() {
    use usb_support::*;
    let (h, f) = keyboard();
    h.quiesce().unwrap();
    let mut bytes = vec![];
    h.save_to(&mut bytes).unwrap();
    // A controller can migrate an Error context even though a USB STALL
    // on this model produces Halted. Only replace the state bits.
    let ep = f.bytes::<32>(OUT + 96);
    let at = bytes.windows(32).position(|w| w == ep).unwrap();
    bytes[at] = (bytes[at] & !7) | 4;
    let (mut a, mut b) = (1u32, 0u32);
    for v in &bytes[12..] {
        a = (a + u32::from(*v)) % 65521;
        b = (b + a) % 65521;
    }
    bytes[8..12].copy_from_slice(&((b << 16) | a).to_le_bytes());
    h.load_from(1, &mut bytes.as_slice()).unwrap();
    h.resume().unwrap();
    f.trb(CMD + 48, EP1 + 65, 0, kind(16) | SLOT | DCI);
    write(&h, DB, 0);
    assert_eq!(f.cc(3), 1);
    assert_eq!(f.dword(OUT + 96) & 7, 3);
    assert_eq!(f.qword(OUT + 104), EP1 + 65);
}

#[test]
fn batch_forget_saturation_does_not_fault_transport() {
    use fyrun_memory::GuestMemoryManager;
    use fyrun_types::MemoryLayout;
    let root = Export::new();
    let m = Arc::new(GuestMemoryManager::new_ram(MemoryLayout::linux_default(), 4 << 20).unwrap());
    let irq = Arc::new(Irq::default());
    let local = LocalDirFsBackend::new(&root.0, false).unwrap();
    let d = Arc::new(VirtioPci::fs(m.clone(), irq.clone(), 19, local, "share", 1, None).unwrap());
    let g = Guest { m, irq, d };
    g.start();
    fuse(&g, 26, 0, &words(&[7, 31, 0, 0]), 0);
    let count = 65537;
    let mut msg = words(&[48 + count * 16, 42, 123, 0, 0, 0, 0, 0, 0, 0, count, 0]);
    for ino in 2..count + 2 {
        msg.extend(words(&[ino, 0, 1, 0]));
    }
    g.put(0x10000, &msg);
    g.desc(base(0), 0x10000, msg.len() as u32, 1, 1);
    g.desc(base(0) + 16, 0x200000, 16, 2, 0);
    g.post(0, 0);
    g.kick(0);
    assert_eq!(g.get(0x200004, 4), (-12i32).to_le_bytes());
    assert_eq!(read(&g.d, 20, 1), 15);
    fuse(&g, 17, 1, &[], 0);
}
