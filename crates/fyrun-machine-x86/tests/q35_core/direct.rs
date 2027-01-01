use crate::common::{kernel, recorder::Recorder};
use fyrun_control::protocol::ControlHandler;
use fyrun_devices::PciSlot;
use fyrun_machine_x86::{Boot, Machine, MachineControlHandle, Topology, X86GuestProfile};
use fyrun_storage::MemoryImageBackend;
use fyrun_types::{BusAccessResult::Handled, Gpa};
use std::{io::Cursor, sync::Arc};

fn machine(hv: Arc<Recorder>, boot: Boot<'_>) -> Machine {
    let t = Topology::new(
        X86GuestProfile::LinuxGpu.blueprint(3).unwrap(),
        4 << 20,
        None,
    )
    .unwrap();
    Machine::new(t, hv, boot).unwrap()
}
fn read<const N: usize>(m: &Machine, addr: u64) -> [u8; N] {
    let mut data = [0; N];
    m.memory().read_gpa(Gpa(addr), &mut data).unwrap();
    data
}
fn checksum(data: &[u8]) {
    assert_eq!(data.iter().copied().fold(0u8, u8::wrapping_add), 0);
}
fn table(m: &Machine, base: u64, name: &[u8; 4]) -> Vec<u8> {
    assert!((0xe0000..0x100000).contains(&base));
    let n = u32::from_le_bytes(read(m, base + 4)) as usize;
    assert!((36..=0x100000 - base as usize).contains(&n));
    let mut data = vec![0; n];
    m.memory().read_gpa(Gpa(base), &mut data).unwrap();
    assert_eq!(&data[..4], name);
    checksum(&data);
    data
}
#[test]
fn direct_rsdp_xsdt_madt_mcfg_and_ecam() {
    let image = kernel::image(&[0xfa, 0xf4]);
    let m = machine(
        Arc::default(),
        Boot::Linux {
            bzimage: &image,
            initrd: &[],
            cmdline: "",
        },
    );
    let ptr = |at| u64::from_le_bytes(read(&m, at));
    assert_eq!(ptr(0x7070), 0xe0000);
    let rsdp = read::<36>(&m, 0xe0000);
    assert_eq!(&rsdp[..8], b"RSD PTR ");
    checksum(&rsdp[..20]);
    checksum(&rsdp);
    let root = ptr(0xe0018);
    assert_eq!(table(&m, root, b"XSDT").len(), 60);
    let fadt = ptr(root + 36);
    table(&m, fadt, b"FACP");
    assert_eq!(
        ptr(fadt + 140),
        u64::from(u32::from_le_bytes(read(&m, fadt + 40)))
    );
    let aml = table(&m, ptr(fadt + 140), b"DSDT");
    for key in [b"_S5_", b"COM1", b"PCI0"] {
        assert!(aml.windows(4).any(|w| w == key));
    }
    let apic = table(&m, ptr(root + 44), b"APIC");
    for (id, entry) in apic[44..68].as_chunks::<8>().0.iter().copied().enumerate() {
        assert_eq!(entry, [0, 8, id as u8, id as u8, 1, 0, 0, 0]);
    }
    assert_eq!(&apic[68..70], &[1, 12]);
    let mcfg = ptr(root + 52);
    table(&m, mcfg, b"MCFG");
    assert_eq!(ptr(mcfg + 44), 0xe0000000);
    assert_eq!(read::<4>(&m, mcfg + 52), [0, 0, 0, 255]);
    let entry = 0x72d0 + 3 * 20;
    assert_eq!(ptr(entry), 0xe0000000);
    assert_eq!(ptr(entry + 8), 0x10000000);
    assert_eq!(u32::from_le_bytes(read(&m, entry + 16)), 2);
}

fn write(m: &Machine, addr: u64, v: u32) {
    assert_eq!(m.bus().mmio_write(Gpa(addr), &v.to_le_bytes()), Handled);
}
fn out(m: &Machine, i: u16, v: u8) {
    assert_eq!(m.bus().io_write(0x3f8 + i, &[v]), Handled);
}
fn reg(m: &Machine, i: u16) -> u8 {
    let mut b = [0];
    assert_eq!(m.bus().io_read(0x3f8 + i, &mut b), Handled);
    b[0]
}
#[test]
fn com1_out2_rdi_thri_eoi_and_restore() {
    let hv = Arc::<Recorder>::default();
    let m = machine(hv.clone(), Boot::Manual);
    write(&m, 0xfec00000, 0x18);
    write(&m, 0xfec00010, 0x8044);
    out(&m, 1, 1);
    out(&m, 2, 1);
    out(&m, 4, 8);
    let h = MachineControlHandle::new(m);
    h.serial_write(b"ab").unwrap();
    let mut m = h.into_machine().unwrap();
    let count = || hv.msgs.lock().unwrap().len();
    assert_eq!(count(), 1);
    assert_eq!(hv.msgs.lock().unwrap()[0].data, 0xc044);
    out(&m, 1, 3);
    assert_eq!(reg(&m, 2), 0xc4);
    let mut snapshot = Cursor::new(Vec::new());
    m.save(&mut snapshot).unwrap();
    out(&m, 2, 3);
    assert_eq!(reg(&m, 2), 0xc2);
    out(&m, 4, 0);
    snapshot.set_position(0);
    m.restore(&mut snapshot).unwrap();
    assert_eq!((reg(&m, 1), reg(&m, 4), reg(&m, 5)), (3, 8, 0x61));
    assert_eq!(reg(&m, 0), b'a');
    m.interrupts().eoi(0x44).unwrap();
    assert_eq!(count(), 2);
    assert_eq!(reg(&m, 0), b'b');
    assert_eq!(reg(&m, 2), 0xc2);
    assert_eq!(reg(&m, 2), 0xc1);
    m.interrupts().eoi(0x44).unwrap();
    assert_eq!(count(), 2);
    out(&m, 4, 0);
    out(&m, 0, b'x');
    assert_eq!(count(), 2);
    out(&m, 4, 8);
    assert_eq!(count(), 3);
}
#[test]
fn com1_loopback_divisor_and_fifo_reset() {
    let m = machine(Arc::default(), Boot::Manual);
    out(&m, 3, 0x83);
    out(&m, 0, 7);
    out(&m, 1, 9);
    assert_eq!((reg(&m, 0), reg(&m, 1)), (7, 9));
    out(&m, 3, 3);
    out(&m, 4, 0x1f);
    assert_eq!(reg(&m, 6), 0xf0);
    out(&m, 1, 1);
    out(&m, 0, 77);
    assert_eq!(reg(&m, 2), 4);
    out(&m, 2, 3);
    assert_eq!((reg(&m, 2), reg(&m, 5)), (0xc1, 0x60));
}
#[test]
fn four_block_slots_restore_independently() {
    let mut m = machine(Arc::default(), Boot::Manual);
    let disk = Arc::new(MemoryImageBackend::new(vec![3; 4096]).unwrap());
    let mut devices = vec![m.attach_virtio_blk(disk.clone(), [6; 20]).unwrap()];
    for slot in [
        PciSlot::VirtioBlk2,
        PciSlot::VirtioBlk3,
        PciSlot::VirtioBlk4,
    ] {
        devices.push(
            m.attach_virtio_blk_at(slot, disk.clone(), [slot as u8; 20])
                .unwrap(),
        );
        assert!(m.attach_virtio_blk_at(slot, disk.clone(), [0; 20]).is_err());
    }
    assert!(
        m.attach_virtio_blk_at(PciSlot::VirtioNet, disk, [1; 20])
            .is_err()
    );
    let cfg = |slot: u8| 0xe0000000 + (u64::from(slot) << 15);
    for (d, slot) in devices.iter().zip([6, 15, 16, 17]) {
        assert_eq!(d.slot() as u8, slot);
        write(&m, cfg(slot) + 16, 0xc0000000 + (u32::from(slot) << 16));
        write(&m, cfg(slot) + 4, 6);
    }
    let mut snap = Cursor::new(vec![]);
    m.save(&mut snap).unwrap();
    for d in &devices {
        write(&m, cfg(d.slot() as u8) + 4, 0);
    }
    snap.set_position(0);
    m.restore(&mut snap).unwrap();
    for d in &devices {
        assert_eq!(d.config_read(4, 2).unwrap() & 6, 6);
        assert_eq!(
            d.config_read(16, 4).unwrap() & !15,
            0xc0000000 + ((d.slot() as u32) << 16)
        );
    }
    m.close().unwrap();
}

#[test]
fn bar_budget_includes_all_virtio_six_nvme_and_xhci() {
    use fyrun_core::MachineBlueprint;
    use fyrun_types::MemoryLayout;
    // 14 x 32 KiB VirtIO, 6 x 16 KiB NVMe and 16 KiB xHCI.
    for (extra, fits) in [(400, false), (556, false), (560, true)] {
        let layout = MemoryLayout {
            pci_mmio32_size: (1284 << 20) + 4096 + (extra << 10),
            ..MemoryLayout::macos_q35()
        };
        let topology =
            Topology::new(MachineBlueprint::new(layout, 1).unwrap(), 4 << 20, None).unwrap();
        assert_eq!(topology.validate_gpu().is_ok(), fits);
    }
}
