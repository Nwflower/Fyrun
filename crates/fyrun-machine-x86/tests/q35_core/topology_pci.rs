use crate::common::*;
use fyrun_core::MachineBlueprint;
use fyrun_hypervisor::MockHypervisorVm;
use fyrun_machine_x86::{Boot, Machine, Topology, X86GuestProfile};
use fyrun_types::{
    BusAccessResult::*, DiskFormat, Gpa, MemoryLayout, SharedPoolSlice, VcpuRunControl, VmmError,
};
use std::sync::Arc;

fn machine() -> Machine {
    Machine::new(
        topology(1),
        Arc::new(MockHypervisorVm::default()),
        Boot::Manual,
    )
    .unwrap()
}

#[test]
fn gpu_window_alignment_capacity_and_reserved_ranges() {
    for p in [X86GuestProfile::LinuxGpu, X86GuestProfile::MacOsQ35] {
        let t = Topology::new(p.blueprint(2).unwrap(), 6 << 30, None).unwrap();
        assert_eq!(t.layout(), MemoryLayout::macos_q35());
        t.validate_gpu().unwrap();
    }
    let mut l = MemoryLayout::linux_default();
    for size in [256, 992] {
        l.pci_mmio32_size = size << 20;
        l.pci_mmio32_base = 0xe000_0000 - l.pci_mmio32_size;
        l.low_ram_limit = l.pci_mmio32_base;
        let t = Topology::new(MachineBlueprint::new(l, 1).unwrap(), 2 << 30, None).unwrap();
        assert!(matches!(t.validate_gpu(), Err(VmmError::InvalidConfig(_))));
    }
    for gpa in [0, 0x40000000, 0xe0000000, 0xfec00000, 1 << 32] {
        assert!(
            Topology::new(
                X86GuestProfile::MacOsQ35.blueprint(1).unwrap(),
                2 << 30,
                Some(SharedPoolSlice {
                    gpa: Gpa(gpa),
                    length: 2 << 20
                })
            )
            .is_err()
        );
    }
}

#[test]
fn custom_split_uses_disjoint_section_offsets() {
    let l = MemoryLayout {
        low_ram_limit: 2 << 20,
        ..MemoryLayout::linux_default()
    };
    let t = Topology::new(MachineBlueprint::new(l, 1).unwrap(), 3 << 20, None).unwrap();
    let m = Machine::new(t, Arc::new(MockHypervisorVm::default()), Boot::Manual).unwrap();
    m.memory().write_gpa(Gpa(1 << 32), &[9]).unwrap();
    let mut b = [0];
    m.memory().read_gpa(Gpa(0), &mut b).unwrap();
    assert_eq!(b, [0]);
    m.memory().read_gpa(Gpa(1 << 32), &mut b).unwrap();
    assert_eq!(b, [9]);
    assert!(m.memory().read_gpa(Gpa(2 << 20), &mut b).is_err());
}

#[test]
fn configuration_lanes_and_reset_are_independent() {
    let m = machine();
    let b = m.bus();
    let ecam = 0xe0000000;
    for (slot, expected) in [(0u32, 0x29c08086), (1, 0x29c18086), (17, u32::MAX)] {
        let addr = 0x80000000 | (slot << 11);
        assert_eq!(b.io_write(0xcf8, &addr.to_le_bytes()), Handled);
        assert_eq!(read(&m, ecam + (u64::from(slot) << 15)), expected);
        let mut v = [0; 2];
        assert_eq!(b.io_read(0xcfe, &mut v), Handled);
        assert_eq!(u16::from_le_bytes(v), (expected >> 16) as u16);
    }
    assert_eq!(read(&m, ecam + 0x1000), u32::MAX);
    assert_eq!(read(&m, ecam + 0x100000), u32::MAX);
    let addr = 0x8000_0404u32;
    b.io_write(0xcf8, &addr.to_le_bytes());
    assert_eq!(m.terminal().unwrap(), VcpuRunControl::Stop);
    b.io_write(0xcf8, &0x80000004u32.to_le_bytes());
    b.io_write(0xcfc, &[6]);
    assert_eq!(read(&m, ecam + 4), 6);
    b.io_write(0xcf9, &[6]);
    assert_eq!(m.terminal().unwrap(), VcpuRunControl::Reboot);
    let mut v = [0; 4];
    b.io_read(0xcf8, &mut v);
    assert_eq!(u32::from_le_bytes(v), 0x80000004);
}

#[test]
fn nvme_probe_move_overlap_and_nonfatal_fault() {
    let disk = Disk::new(false);
    let mut m = machine();
    disk.attach(&mut m, DiskFormat::RawSparse);
    let other = BAR + 0x4000;
    write(&m, NVME + 16, u32::MAX);
    assert_eq!(read(&m, NVME + 16), 0xffffc004);
    write(&m, NVME + 16, other as u32);
    assert_eq!(m.bus().mmio_read(Gpa(BAR), &mut [0; 4]), Unmapped);
    assert_eq!(read(&m, other + 8), 0x10400);
    let disk2 = Disk::new(false);
    m.attach_image(
        fyrun_devices::PciSlot::NvmeOpenCore,
        &disk2.0,
        DiskFormat::RawSparse,
        19,
    )
    .unwrap();
    write(&m, NVME + 0x8010, BAR as u32);
    write(&m, NVME + 0x8004, 6);
    let generation = m.bus().generation().unwrap();
    assert_eq!(
        m.bus()
            .mmio_write(Gpa(NVME + 16), &(BAR as u32).to_le_bytes()),
        Fault
    );
    assert_eq!(m.bus().generation().unwrap(), generation);
    assert_eq!(read(&m, NVME + 16), other as u32 | 4);
    assert_eq!(m.bus().mmio_write(Gpa(other + 1), &[0]), Fault);
    assert_eq!(m.terminal().unwrap(), VcpuRunControl::Stop);
    m.close().unwrap()
}
