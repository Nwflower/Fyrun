use crate::common::{recorder::Recorder, section};
use fyrun_core::bus::BusRegionId;
use fyrun_devices::{
    PciSlot,
    pc::{PmConfig, VirtualClock, Window, smc::Osk},
};
use fyrun_hypervisor::MockHypervisorVm;
use fyrun_machine_x86::{
    BarMapper, Boot, Machine, PciFunction, PlatformOptions, Topology, X86GuestProfile,
};
use fyrun_types::{
    BusAccessResult::{self as Access, Handled},
    Gpa, IoAccess, IoDirection, MmioHandler, VcpuExitReason as Exit, VcpuRunControl as Run,
    VmmError,
};
use std::{
    io::Cursor,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

#[derive(Default)]
struct Clock(AtomicU64);
impl VirtualClock for Clock {
    fn now_ns(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}
fn topology() -> Topology {
    Topology::new(
        X86GuestProfile::LinuxGpu.blueprint(1).unwrap(),
        4 << 20,
        None,
    )
    .unwrap()
}
fn machine(options: PlatformOptions) -> Machine {
    Machine::with_platform(
        topology(),
        Arc::new(MockHypervisorVm::default()),
        Boot::Manual,
        options,
    )
    .unwrap()
}
fn out(m: &Machine, p: u16, d: &[u8]) {
    assert_eq!(m.bus().io_write(p, d), Handled, "{p:#x}");
}
fn input<const N: usize>(m: &Machine, p: u16) -> [u8; N] {
    let mut d = [0; N];
    assert_eq!(m.bus().io_read(p, &mut d), Handled, "{p:#x}");
    d
}
fn mmio(m: &Machine, g: u64, v: u32) {
    assert_eq!(m.bus().mmio_write(Gpa(g), &v.to_le_bytes()), Handled);
}
fn read(m: &Machine, g: u64) -> u32 {
    let mut data = [0; 4];
    assert_eq!(m.bus().mmio_read(Gpa(g), &mut data), Handled);
    u32::from_le_bytes(data)
}
fn select_osk(m: &Machine, name: &[u8; 4]) {
    out(m, 0x304, &[0x10]);
    for b in name {
        out(m, 0x300, &[*b]);
    }
    out(m, 0x300, &[32]);
    assert_eq!(input(m, 0x304), [5]);
}

#[test]
fn platform_snapshot_restores_in_flight_protocols_and_private_vars() {
    let clock = Arc::new(Clock::default());
    let make = || {
        Machine::with_platform(
            topology(),
            Arc::new(MockHypervisorVm::default()),
            Boot::Ovmf {
                code: &[0xea; 4096],
                vars: &[0x11; 4096],
            },
            PlatformOptions {
                osk: Some(Osk::new(std::array::from_fn(|i| i as u8))),
                clock: clock.clone(),
                ..Default::default()
            },
        )
        .unwrap()
    };
    let mut m = make();
    select_osk(&m, b"OSK0");
    for b in 0..32 {
        assert_eq!(input(&m, 0x300), [b]);
    }
    select_osk(&m, b"OSK1");
    assert_eq!(input(&m, 0x300), [32]);
    out(&m, 0x510, &[0, 0]);
    assert_eq!(input(&m, 0x511), [b'Q']);
    out(&m, 0xcf9, &[0x0a]);
    out(&m, 0x602, &[0, 1]);
    m.acpi_pm().press_power_button().unwrap();
    out(&m, 0x3fb, &[0x80]);
    out(&m, 0x3f8, &[23]);
    out(&m, 0x70, &[0x41]);
    out(&m, 0x71, &[0x99]);
    out(&m, 0x43, &[0xb0]);
    out(&m, 0x42, &[0x34]);
    out(&m, 0x61, &[1]);
    m.memory().write_gpa(Gpa(0xffffe000), &[0x78]).unwrap();
    let mut data = Cursor::new(vec![]);
    let sections = m.save(&mut data).unwrap();
    for kind in [
        "fw_cfg",
        "acpi-pm",
        "ich9-rst-cnt",
        "isa",
        "pci-intx",
        "q35",
        "applesmc",
    ] {
        assert!(
            sections.iter().any(|s| s.device_kind == kind),
            "{kind}: {sections:?}"
        );
    }
    let mut target = make();
    clock.0.store(1_000_000_000, Ordering::Relaxed);
    data.set_position(0);
    target.restore(&mut data).unwrap();
    assert_eq!(input(&target, 0x300), [33]);
    assert_eq!(input(&target, 0x511), [b'E']);
    assert_eq!(input(&target, 0xcf9), [0x0a]);
    assert_eq!(target.terminal().unwrap(), Run::Stop);
    assert!(target.acpi_pm().sci_asserted().unwrap());
    assert_eq!(input(&target, 0x3f8), [23]);
    assert_eq!(input(&target, 0x71), [0x99]);
    assert_eq!(input(&target, 0x608), [0; 4]);
    out(&target, 0x42, &[0x12]);
    assert_eq!(input(&target, 0x42), [0x34]);
    assert_eq!(input(&target, 0x42), [0x12]);
    assert_eq!(input::<1>(&target, 0x61)[0] & 0x21, 1);
    clock.0.store(2_000_000_000, Ordering::Relaxed);
    assert_eq!(input::<1>(&target, 0x61)[0] & 0x21, 0x21);
    assert_eq!(u32::from_le_bytes(input(&target, 0x608)), 3_579_545);
    let mut value = [0];
    target
        .memory()
        .read_gpa(Gpa(0xffffe000), &mut value)
        .unwrap();
    assert_eq!(value, [0x78]);
    assert!(target.memory().write_gpa(Gpa(0xfffff000), &[0]).is_err());
}

fn dma(m: &Machine, selector: u16, len: u32) -> Vec<u8> {
    let mut desc = (u32::from(selector) << 16 | 10).to_be_bytes().to_vec();
    desc.extend(len.to_be_bytes());
    desc.extend(0x2000u64.to_be_bytes());
    m.memory().write_gpa(Gpa(0x1000), &desc).unwrap();
    out(m, 0x514, &[0; 4]);
    out(m, 0x518, &0x1000u32.to_be_bytes());
    let mut done = [1; 4];
    m.memory().read_gpa(Gpa(0x1000), &mut done).unwrap();
    assert_eq!(done, [0; 4]);
    let mut data = vec![0; len as usize];
    m.memory().read_gpa(Gpa(0x2000), &mut data).unwrap();
    data
}
#[test]
fn firmware_directory_dma_and_aligned_aperture() {
    let options = |base| PlatformOptions {
        mmio64: Some(Window {
            base,
            size: 1 << 30,
        }),
        reserved_end: (5 << 30) + 1,
        ..Default::default()
    };
    let bad = Machine::with_platform(
        topology(),
        Arc::new(MockHypervisorVm::default()),
        Boot::Manual,
        options((5 << 30) + 4096),
    );
    assert!(matches!(bad,Err(VmmError::InvalidConfig(e)) if e.contains("reserved-memory-end")));
    let m = machine(options(6 << 30));
    let dir = dma(&m, 0x19, 4 + 7 * 64);
    assert_eq!(&dir[..4], &7u32.to_be_bytes());
    let mut names = std::collections::BTreeSet::new();
    for file in dir[4..].as_chunks::<64>().0 {
        let name = std::str::from_utf8(&file[8..])
            .unwrap()
            .trim_end_matches('\0');
        let size = u32::from_be_bytes(file[..4].try_into().unwrap());
        let sel = u16::from_be_bytes(file[4..6].try_into().unwrap());
        let bytes = dma(&m, sel, size);
        assert!(names.insert(name));
        match name {
            "etc/acpi/rsdp" => assert!(bytes.starts_with(b"RSD PTR ")),
            "etc/acpi/tables" => assert!(bytes.windows(4).any(|w| w == b"MCFG")),
            "etc/table-loader" => {
                assert!(bytes.len().is_multiple_of(128) && bytes.starts_with(&1u32.to_le_bytes()))
            }
            "etc/smbios/smbios-anchor" => assert!(bytes.starts_with(b"_SM")),
            "etc/smbios/smbios-tables" => assert!(bytes.windows(9).any(|w| w == b"Reims Q35")),
            "etc/e820" => {
                assert_eq!(bytes.len(), 40);
                assert_eq!(&bytes[8..16], &(4u64 << 20).to_le_bytes());
            }
            "etc/reserved-memory-end" => assert_eq!(bytes, (6u64 << 30).to_le_bytes()),
            _ => panic!("unexpected file {name}"),
        }
    }
    assert_eq!(
        m.bus().io_write(0x518, &u32::MAX.to_be_bytes()),
        Access::Fault
    );
}

#[test]
fn sci_delivery_ack_and_s5() {
    let hv = Arc::new(Recorder::default());
    let m = Machine::with_platform(
        topology(),
        hv.clone(),
        Boot::Manual,
        PlatformOptions {
            pm: PmConfig {
                base: 0x800,
                timer_32bit: true,
                s5: 5,
            },
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(read(&m, 0xe00f8040), 0x801);
    mmio(&m, 0xfec00000, 0x22);
    mmio(&m, 0xfec00010, 0x8051);
    m.acpi_pm().press_power_button().unwrap();
    assert!(!m.acpi_pm().sci_asserted().unwrap());
    out(&m, 0x802, &[0, 1]);
    assert_eq!(hv.msgs.lock().unwrap()[0].data, 0xc051);
    out(&m, 0x800, &[0, 1]);
    m.interrupts().eoi(0x51).unwrap();
    assert_eq!(hv.msgs.lock().unwrap().len(), 1);
    out(&m, 0x804, &0x2000u16.to_le_bytes());
    assert_eq!(m.terminal().unwrap(), Run::Stop);
    out(&m, 0x804, &0x3400u16.to_le_bytes());
    assert_eq!(m.terminal().unwrap(), Run::Shutdown);
}
#[test]
fn serial_debug_disconnect_and_guest_reset() {
    let write = |port, data, size| {
        Exit::IoPort(IoAccess {
            port,
            size,
            direction: IoDirection::Write,
            data,
            instruction_len: 1,
        })
    };
    let hv = MockHypervisorVm::with_scripted_exits(vec![
        write(0xcf8, 0x80000404, 4),
        write(0x402, 0xaa, 1),
        write(0xcf9, 6, 1),
        Exit::Unknown(1),
    ]);
    let mut m = Machine::new(topology(), Arc::new(hv), Boot::Manual).unwrap();
    let serial = m.take_com1().unwrap();
    let debug = m.take_debugcon().unwrap();
    assert_eq!(input(&m, 0x402), [0xe9]);
    assert_eq!(input(&m, 0x3fd), [0x60]);
    out(&m, 0x3fb, &[0x80]);
    out(&m, 0x3f8, &[1]);
    out(&m, 0x3fb, &[3]);
    out(&m, 0x3f8, b"S");
    out(&m, 0x402, b"D");
    assert_eq!(serial.try_recv().unwrap(), b'S');
    assert_eq!(debug.try_recv().unwrap(), b'D');
    drop(debug);
    m.resume().unwrap();
    assert_eq!(m.join().unwrap(), Run::Reboot);
    assert_eq!(u32::from_le_bytes(input(&m, 0xcf8)), 0x80000404);
    assert_eq!(m.with_cpu(0, |cpu| cpu.get_x86_regs()).unwrap().rip, 3);
}

#[test]
fn reject_q35_v1_and_different_optional_msr_set() {
    let mut m = machine(Default::default());
    let mut stream = Cursor::new(vec![]);
    let info = m.save(&mut stream).unwrap();
    let (version, payload) = section::q35(stream.get_ref(), &info);
    for (legacy, reason) in [
        (true, "v1 lacks complete CPU/MSR state"),
        (false, "incompatible MSR index"),
    ] {
        let mut data = stream.clone();
        if legacy {
            data.get_mut()[version..version + 4].copy_from_slice(&1u32.to_le_bytes());
        } else {
            // Replace SPEC_CTRL with a different optional ID, keeping the count intact.
            let pair = [0x48u64, 0, 0x6e0, 0].map(u64::to_le_bytes);
            let at = payload
                + data.get_ref()[payload..]
                    .windows(32)
                    .position(|w| w == pair.as_flattened())
                    .unwrap();
            data.get_mut()[at..at + 8].copy_from_slice(&0x49u64.to_le_bytes());
        }
        data.set_position(0);
        let mut target = machine(Default::default());
        let e = target.restore(&mut data).unwrap_err();
        assert!(e.to_string().contains(reason), "{e}");
        assert!(target.resume().is_err());
    }
}

#[test]
fn routed_intx_snapshot_does_not_replay_or_lose_sources() {
    let hv = Arc::new(Recorder::default());
    let mut m = Machine::new(topology(), hv.clone(), Boot::Manual).unwrap();
    let (gsi, a) = m.pci_irq(PciSlot::Xhci, 0).unwrap();
    let (other, b) = m.pci_irq(PciSlot::VirtioNet, 2).unwrap();
    assert_eq!((gsi, other), (21, 21));
    assert!(a.set_gsi_level(20, true).is_err());
    mmio(&m, 0xfec00000, 0x10 + 2 * gsi);
    mmio(&m, 0xfec00010, 0x8052);
    a.set_gsi_level(gsi, true).unwrap();
    b.set_gsi_level(gsi, true).unwrap();
    let mut data = Cursor::new(vec![]);
    m.save(&mut data).unwrap();
    a.set_gsi_level(gsi, false).unwrap();
    b.set_gsi_level(gsi, false).unwrap();
    m.interrupts().eoi(0x52).unwrap();
    data.set_position(0);
    m.restore(&mut data).unwrap();
    assert_eq!(hv.msgs.lock().unwrap().len(), 1);
    a.set_gsi_level(gsi, false).unwrap();
    m.interrupts().eoi(0x52).unwrap();
    assert_eq!(hv.msgs.lock().unwrap().len(), 2);
    b.set_gsi_level(gsi, false).unwrap();
    m.interrupts().eoi(0x52).unwrap();
    assert_eq!(hv.msgs.lock().unwrap().len(), 2);
}

struct Dummy(Option<BusRegionId>);
impl MmioHandler for Dummy {
    fn mmio_read(&self, _: u64, d: &mut [u8]) -> Access {
        d.fill(7);
        Handled
    }
    fn mmio_write(&self, _: u64, _: &[u8]) -> Access {
        Handled
    }
}
impl PciFunction for Dummy {
    fn config_read(&self, _: u16, _: usize) -> Result<u32, VmmError> {
        Ok(0x12345678)
    }
    fn config_write(
        &mut self,
        bars: &BarMapper<'_>,
        o: u16,
        _: usize,
        v: u32,
    ) -> Result<Access, VmmError> {
        assert_eq!(o, 16);
        bars.set(
            &mut self.0,
            (v != 0).then_some(Gpa(v.into())),
            4096,
            Arc::new(Self(None)),
        )
    }
}
#[test]
fn registered_function_uses_both_config_paths_and_checked_bar_moves() {
    let mut m = machine(Default::default());
    m.register_pci(PciSlot::Xhci, Dummy(None)).unwrap();
    assert!(m.register_pci(PciSlot::Xhci, Dummy(None)).is_err());
    let cfg = 0xe0028000;
    assert_eq!(read(&m, cfg), 0x12345678);
    out(&m, 0xcf8, &0x80002810u32.to_le_bytes());
    out(&m, 0xcfc, &0x40000000u32.to_le_bytes());
    assert_eq!(read(&m, 0x40000000), 0x07070707);
    assert_eq!(
        m.bus().mmio_write(Gpa(cfg + 16), &0x1000u32.to_le_bytes()),
        Access::Fault
    );
    assert_eq!(read(&m, 0x40000000), 0x07070707);
    mmio(&m, cfg + 16, 0x40100000);
    assert_eq!(
        m.bus().mmio_read(Gpa(0x40000000), &mut [0]),
        Access::Unmapped
    );
    assert_eq!(read(&m, 0x40100000), 0x07070707);
    assert!(matches!(
        m.save(&mut Cursor::new(vec![])),
        Err(VmmError::Unsupported(_))
    ));
}

mod restore;
mod restore_disk;
