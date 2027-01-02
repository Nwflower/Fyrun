use crate::common::{
    BAR, Disk, NVME, endpoint_io::*, endpoints::*, read, recorder::Recorder, topology, write,
};
use fyrun_devices::{
    PciSlot::{self, *},
    pc::{VirtualClock, smc::Osk},
};
use fyrun_gpu_reims::MockReimsGpuBackend;
use fyrun_machine_x86::{Boot, Machine, PlatformOptions};
use fyrun_storage::{Qcow2Backend, RawImageBackend};
use fyrun_types::{
    BlockBackend, BusAccessResult::*, DiskFormat, DisplayMode, Gpa, GuestArch, ReimsGpuConfig,
    VmStateSection,
};
use std::{
    io::Cursor,
    sync::{Arc, atomic::Ordering},
};

struct Clock;
impl VirtualClock for Clock {
    fn now_ns(&self) -> u64 {
        0
    }
}
fn base(slot: PciSlot) -> u64 {
    BAR + ((slot as u64) << 16)
}
fn both(m: &Machine, slot: PciSlot, off: u32) -> u32 {
    let addr = 0x80000000 | (slot as u32) << 11 | off;
    assert_eq!(m.bus().io_write(0xcf8, &addr.to_le_bytes()), Handled);
    let mut b = [0; 4];
    assert_eq!(m.bus().io_read(0xcfc, &mut b), Handled);
    let d = reg(m, cfg(slot) + u64::from(off));
    assert_eq!(d, u32::from_le_bytes(b));
    d
}
fn enumerate(m: &Machine) {
    for (slot, id, class) in [
        (HostBridge, 0x29c08086, 0x060000),
        (RootPort, 0x29c18086, 0x060400),
        (Ich9Lpc, 0x29188086, 0x060100),
        (ReimsGraphics, 0x52471234, 0x038000),
    ] {
        assert_eq!(both(m, slot, 0), id);
        assert_eq!(both(m, slot, 8) >> 8, class);
        assert_eq!(both(m, slot, 0x3c) >> 8 & 0xff, 0);
    }
    let gpu = cfg(ReimsGraphics);
    for (off, mask, addr) in [
        (16, 0xfffff000, 0x91000000),
        (20, 0, 0),
        (24, 0xc000000c, 0x40000000),
        (28, u32::MAX, 0),
        (32, 0xffc00000, 0x90000000),
        (36, 0xf0000008, 0x80000000),
    ] {
        write(m, gpu + off, u32::MAX);
        assert_eq!(both(m, ReimsGraphics, off as u32), mask);
        write(m, gpu + off, addr);
    }
    write(m, gpu + 4, 6);
    for (slot, id, class, size) in DEVICES {
        let c = cfg(slot);
        assert_eq!(both(m, slot, 0), id);
        assert_eq!(both(m, slot, 8) >> 8, class);
        assert_eq!(both(m, slot, 0x3c) >> 8 & 255, 1);
        let wide = size == 0x4000;
        for off in (16..40).step_by(4) {
            write(m, c + off, u32::MAX);
            let mask = match off {
                16 => (size as u32).wrapping_neg() | if wide { 4 } else { 0 },
                20 if wide => u32::MAX,
                _ => 0,
            };
            assert_eq!(both(m, slot, off as u32), mask);
            write(m, c + off, if off == 16 { base(slot) as u32 } else { 0 });
        }
        both(m, slot, 4);
        assert_eq!(m.bus().io_write(0xcfc, &[6]), Handled);
        assert_eq!(reg(m, c + 4) & 6, 6);
    }
    let bus = m.bus().snapshot().unwrap();
    let entries = bus.mmio().entries();
    assert!(
        entries
            .windows(2)
            .all(|w| w[0].base.0 + w[0].size <= w[1].base.0)
    );
    for (slot, _, _, size) in DEVICES {
        assert!(
            entries
                .iter()
                .any(|e| e.base.0 == base(slot) && e.size == size)
        );
        let c = cfg(slot);
        let original = reg(m, c + 16);
        let other = if slot == Xhci { VirtioBlk } else { Xhci };
        for conflict in [base(other), 0x40000000, 0x80000000, 0x91000000] {
            let generation = m.bus().generation().unwrap();
            assert_eq!(
                m.bus()
                    .mmio_write(Gpa(c + 16), &(conflict as u32).to_le_bytes()),
                Fault
            );
            assert_eq!(m.bus().generation().unwrap(), generation);
            assert_eq!(reg(m, c + 16), original);
        }
    }
}

fn save(m: &mut Machine) -> (Vec<u8>, Vec<VmStateSection>) {
    let mut stream = Cursor::new(vec![]);
    let sections = m.save(&mut stream).unwrap();
    (stream.into_inner(), sections)
}
fn equal(a: &[u8], b: &[u8]) {
    assert_eq!(a.len(), b.len());
    assert_eq!(a.iter().zip(b).position(|(a, b)| a != b), None);
}
fn payload(len: usize, sections: &[VmStateSection], kind: &str) -> std::ops::Range<usize> {
    let mut end = len - 8;
    for s in sections.iter().rev() {
        let start = end - s.payload_len as usize;
        if s.device_kind == kind {
            return start..end;
        }
        end = start - 20 - s.device_kind.len() - s.instance_id.len();
    }
    panic!("missing {kind} section")
}
fn moved_bar(slot: PciSlot) -> u64 {
    match slot {
        VirtioNet => base(VirtioSoundOut),
        VirtioSoundOut => base(VirtioNet),
        _ => base(slot) + 0x100000,
    }
}
fn check_mutated(m: &mut Machine, before: &[u8]) {
    equal(before, &save(m).0);
    for (slot, _, _, _) in DEVICES {
        let addr = moved_bar(slot);
        assert_eq!(reg(m, cfg(slot) + 16) & !15, addr as u32);
        if slot == VirtioSoundIn {
            assert_eq!(m.bus().mmio_read(Gpa(addr), &mut [0; 4]), Unmapped);
        } else {
            reg(m, addr);
        }
        if addr == base(slot) + 0x100000 {
            assert_eq!(m.bus().mmio_read(Gpa(base(slot)), &mut [0; 4]), Unmapped);
        }
    }
}

#[test]
fn hda_pci_and_snapshot_require_matching_devices() {
    let mut m = Machine::new(topology(1), Arc::new(Recorder::default()), Boot::Manual).unwrap();
    let original = save(&mut m).0;
    m.attach_hda(None).unwrap();
    assert_eq!(both(&m, Ich9Hda, 0), 0x293e8086);
    assert_eq!(both(&m, Ich9Hda, 8) >> 8, 0x040300);
    assert_eq!(both(&m, Ich9Hda, 0x3c) >> 8, 1);
    write(&m, cfg(Ich9Hda) + 16, u32::MAX);
    assert_eq!(reg(&m, cfg(Ich9Hda) + 16), 0xffffc004);
    crate::common::map(&m, Ich9Hda);
    let bar = base(Ich9Hda);
    write(&m, bar + 8, 1);
    let (snapshot, sections) = save(&mut m);
    assert!(
        sections
            .iter()
            .any(|s| s.device_kind == "ich9-hda" && s.instance_id == "00:1b.0-gsi16")
    );
    let err = m.restore(&mut Cursor::new(original)).unwrap_err();
    assert!(err.to_string().contains("ich9-hda"), "{err}");
    assert_eq!(reg(&m, bar + 8), 1);
    write(&m, bar + 8, 0);
    write(&m, cfg(Ich9Hda) + 4, 0);
    m.restore(&mut Cursor::new(snapshot)).unwrap();
    assert_eq!(reg(&m, bar + 8), 1);
    m.close().unwrap();
}

#[test]
fn full_q35_dma_irqs_and_transactional_bar_restore() {
    let disk = Disk::new(true);
    let hv = Arc::new(Recorder::default());
    let opts = PlatformOptions {
        osk: Some(Osk::new([42; 64])),
        clock: Arc::new(Clock),
        ..Default::default()
    };
    let mut m = Machine::with_platform(topology(1), hv.clone(), Boot::Manual, opts).unwrap();
    let net = Arc::new(Nic::default());
    let backend = Arc::new(Qcow2Backend::open_read_write(&disk.0).unwrap());
    let h = attach(&mut m, backend.clone(), net.clone());
    m.attach_gpu(
        ReimsGpuConfig {
            guest_arch: GuestArch::X86_64,
            displays: vec![DisplayMode {
                width: 640,
                height: 480,
                refresh_hz: 60,
            }],
            pool_base: Gpa(0),
            pool_size: 0,
            enable_dirty_scanout_watch: false,
            enable_route_doorbell: false,
        },
        Default::default(),
        Box::new(|host| Ok(Arc::new(MockReimsGpuBackend::new(host, true, (Gpa(0), 0))?))),
    )
    .unwrap();
    let com = m.take_com1().unwrap();
    assert_eq!(m.bus().io_write(0x3f8, b"Q"), Handled);
    assert_eq!(com.try_recv().unwrap(), b'Q');
    assert_eq!(m.bus().io_write(0x304, &[0x10]), Handled);
    assert!(!m.acpi_pm().sci_asserted().unwrap());
    // The same fully populated machine advertises both firmware table sets.
    assert_eq!(m.bus().io_write(0x510, &0x19u16.to_le_bytes()), Handled);
    let mut directory = [0; 4 + 6 * 64];
    for b in &mut directory {
        assert_eq!(m.bus().io_read(0x511, std::slice::from_mut(b)), Handled);
    }
    let files = String::from_utf8_lossy(&directory);
    for name in [
        "etc/acpi/rsdp",
        "etc/acpi/tables",
        "etc/smbios/smbios-anchor",
        "etc/smbios/smbios-tables",
    ] {
        assert!(files.contains(name));
    }
    enumerate(&m);
    nvme_rw(&m, base(NvmeSystem));
    let mut sector = [0; 512];
    backend.read_at(512, &mut sector).unwrap();
    assert_eq!(sector, [0xa7; 512]);
    xhci_msi(&m, &h, &hv);
    virtio_io(&m, &hv, &net);
    write(&m, base(Xhci) + 0x78, 17);
    write(&m, cfg(Xhci) + 20, u32::MAX);
    let (saved, sections) = save(&mut m);
    for kind in [
        "nvme",
        "xhci",
        "virtio-net",
        "virtio-blk",
        "virtio-sound-out",
        "virtio-sound-in",
        "reims-graphics-pci",
        "applesmc",
        "acpi-pm",
        "isa",
        "fw_cfg",
    ] {
        assert!(sections.iter().any(|s| s.device_kind == kind), "{kind}");
    }
    write(&m, cfg(Xhci) + 20, 0);
    write(&m, base(Xhci) + 0x78, 3);
    h.unplug(8).unwrap();
    write(&m, base(NvmeSystem) + 0x14, 0);
    m.memory().write_gpa(Gpa(0x6000), &[0x5a; 512]).unwrap();
    for (slot, _, _, size) in DEVICES {
        if size == 0x8000 {
            assert_eq!(m.bus().mmio_write(Gpa(base(slot) + 20), &[0]), Handled);
        }
        write(&m, cfg(slot) + 4, 0);
    }
    for (slot, _, _, _) in DEVICES {
        let moved = moved_bar(slot);
        write(&m, cfg(slot) + 16, moved as u32);
        if slot != VirtioSoundIn {
            write(&m, cfg(slot) + 4, 6);
        }
    }
    let before = save(&mut m).0;
    let mut bad = saved.clone();
    let xhci = payload(saved.len(), &sections, "xhci");
    bad[xhci.end - 1] ^= 1;
    let generation = m.bus().generation().unwrap();
    let err = m.restore(&mut Cursor::new(bad)).unwrap_err();
    assert!(err.to_string().contains("xHCI"), "{err}");
    assert_eq!(m.bus().generation().unwrap(), generation);
    check_mutated(&mut m, &before);

    // Inject a real commit failure after all restored windows were installed.
    net.fail_mac.store(true, Ordering::SeqCst);
    let err = m.restore(&mut Cursor::new(&saved)).unwrap_err();
    assert!(
        err.to_string().contains("injected net resume failure"),
        "{err}"
    );
    assert!(!err.to_string().contains("rollback failed"), "{err}");
    check_mutated(&mut m, &before);
    m.restore(&mut Cursor::new(&saved)).unwrap();
    equal(&saved, &save(&mut m).0);
    for (slot, _, _, size) in DEVICES {
        assert_eq!(reg(&m, cfg(slot) + 16) & !15, base(slot) as u32);
        assert_eq!(reg(&m, cfg(slot) + 4) & 6, 6);
        assert_eq!(
            m.bus().mmio_read(Gpa(base(slot) + 0x100000), &mut [0; 4]),
            Unmapped
        );
        if size == 0x8000 {
            assert_eq!(get::<1>(&m, base(slot) + 20), [15]);
            submit(&m, slot, false);
        }
    }
    assert_eq!(net.frames.lock().unwrap().len(), 2);
    assert_eq!(reg(&m, base(NvmeSystem) + 0x1c) & 1, 1);
    assert_eq!(reg(&m, cfg(Xhci) + 20), u32::MAX);
    assert_eq!(reg(&m, base(Xhci) + 0x78), 17);
    h.key(8, 4, false).unwrap();
    m.close().unwrap();
}

#[test]
fn raw_rw_second_nvme_same_irq_and_disabled_restore() {
    let disk = Disk::new(false);
    let raw = Disk::new(false);
    let mut m = Machine::new(topology(1), Arc::new(Recorder::default()), Boot::Manual).unwrap();
    disk.attach(&mut m, DiskFormat::RawSparse);
    let backend = Arc::new(RawImageBackend::open_read_write(&raw.0, 512).unwrap());
    m.attach_nvme(NvmeOpenCore, backend, 19).unwrap();
    let addr = base(NvmeOpenCore);
    write(&m, cfg(NvmeOpenCore) + 16, addr as u32);
    let stale = save(&mut m).0;
    // This test writes without `resume`, which would advance the file time. Let the
    // system clock tick so the write itself gets a later one.
    std::thread::sleep(std::time::Duration::from_millis(50));
    write(&m, cfg(NvmeOpenCore) + 4, 6);
    nvme_rw(&m, addr);
    // Restoring a snapshot saved before disk writes must be rejected.
    let err = m.restore(&mut Cursor::new(stale)).unwrap_err();
    assert!(err.to_string().contains("generation mismatch"), "{err}");
    // Restoring a snapshot taken after the writes with disabled BAR0 succeeds.
    write(&m, cfg(NvmeOpenCore) + 4, 0);
    let saved = save(&mut m).0;
    write(&m, cfg(NvmeOpenCore) + 4, 6);
    write(&m, NVME + 4, 0);
    m.restore(&mut Cursor::new(saved)).unwrap();
    assert_eq!(m.bus().mmio_read(Gpa(addr), &mut [0; 4]), Unmapped);
    assert_eq!(read(&m, BAR + 8), 0x10400);
    m.close().unwrap();
}

#[test]
fn overlapping_valid_sections_undo_partial_reconciliation_and_restore_high_bar() {
    use fyrun_devices::pc::Window;
    let opts = PlatformOptions {
        mmio64: Some(Window {
            base: 1 << 32,
            size: 1 << 30,
        }),
        clock: Arc::new(Clock),
        ..Default::default()
    };
    let mut m = Machine::with_platform(
        topology(1),
        Arc::new(Recorder::default()),
        Boot::Manual,
        opts,
    )
    .unwrap();
    attach(
        &mut m,
        Arc::new(RamDisk::default()),
        Arc::new(Nic::default()),
    );
    let x = cfg(Xhci);
    let high = (1u64 << 32) + 0x10000;
    write(&m, x + 16, 0x10000);
    write(&m, x + 20, 1);
    write(&m, x + 4, 6);
    for slot in [VirtioNet, VirtioBlk] {
        write(&m, cfg(slot) + 16, base(slot) as u32);
        write(&m, cfg(slot) + 4, 6);
    }
    let (saved, sections) = save(&mut m);
    write(&m, cfg(VirtioNet) + 4, 0);
    write(&m, cfg(VirtioBlk) + 16, base(VirtioNet) as u32);
    write(&m, x + 4, 0);
    let (before, info) = save(&mut m);
    // Splice an independently valid blk payload over an enabled net BAR.
    let mut conflict = saved.clone();
    conflict[payload(saved.len(), &sections, "virtio-blk")]
        .copy_from_slice(&before[payload(before.len(), &info, "virtio-blk")]);
    let err = m.restore(&mut Cursor::new(conflict)).unwrap_err();
    assert!(
        err.to_string().contains("overlapping virtio-blk BAR0"),
        "{err}"
    );
    equal(&before, &save(&mut m).0);
    assert_eq!(m.bus().mmio_read(Gpa(high), &mut [0; 4]), Unmapped);
    assert_eq!(
        m.bus().mmio_read(Gpa(base(VirtioBlk)), &mut [0; 4]),
        Unmapped
    );
    assert_eq!(reg(&m, base(VirtioNet) + 0x3000), (8 << 20) / 512);
    m.restore(&mut Cursor::new(saved)).unwrap();
    assert_eq!(reg(&m, high), 0x0100_0040);
    assert_eq!(reg(&m, base(VirtioNet) + 0x3000), 2);
    assert_eq!(reg(&m, base(VirtioBlk) + 0x3000), (8 << 20) / 512);
    m.close().unwrap();
}
