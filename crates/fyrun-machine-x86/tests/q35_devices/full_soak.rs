//! The same guest-visible device traffic and full snapshot on 100 independent machines.
use crate::common::{endpoint_io, endpoints::*, recorder::Recorder, virtio_io};
use fyrun_devices::{
    PciSlot::{self, *},
    pc::{VirtualClock, smc::Osk},
};
use fyrun_hypervisor::MockHypervisorVm;
use fyrun_machine_x86::{Boot, Machine, PlatformOptions, Topology, X86GuestProfile};
use fyrun_types::{
    BusAccessResult::Handled, Gpa, IoAccess, IoDirection, VcpuExitReason, VcpuRunControl,
};
use std::{
    fs,
    io::Cursor,
    path::Path,
    sync::{Arc, atomic::Ordering},
    time::Instant,
};
use virtio_io::{DISPLAY, Pattern, check_ready, display, receive, setup};

struct Clock;
impl VirtualClock for Clock {
    fn now_ns(&self) -> u64 {
        0
    }
}

fn write(m: &Machine, addr: u64, v: u32) {
    assert_eq!(m.bus().mmio_write(Gpa(addr), &v.to_le_bytes()), Handled);
}
fn base(slot: PciSlot) -> u64 {
    0xc000_0000 + (slot as u64) * 65536
}
fn map(m: &Machine, slot: PciSlot) {
    write(m, cfg(slot) + 16, base(slot) as u32);
    write(m, cfg(slot) + 4, 6);
}

fn cold_boot(hv: Arc<Recorder>) -> Machine {
    let topology = Topology::new(
        X86GuestProfile::LinuxGpu.blueprint(1).unwrap(),
        1 << 20,
        None,
    )
    .unwrap();
    let opts = PlatformOptions {
        osk: Some(Osk::new([42; 64])),
        clock: Arc::new(Clock),
        ..Default::default()
    };
    let mut m = Machine::with_platform(topology, hv, Boot::Manual, opts).unwrap();
    m.set_rtc_epoch(1_700_000_000).unwrap();
    m
}

fn no_scratch() {
    // Sibling tests in this binary share the PID and may momentarily hold a
    // staging file during a concurrent restore; a leaked file never clears.
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.debug/tmp");
    let pid = std::process::id();
    let scratch = format!("q35-restore-{pid}-");
    let partial = format!(".q35-{pid}-");
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let mut leftover = Vec::new();
        for entry in fs::read_dir(&root).unwrap() {
            let file = entry.unwrap().file_name();
            let name = file.to_string_lossy().into_owned();
            if name.starts_with(&scratch) || name.starts_with(&partial) {
                leftover.push(name);
            }
        }
        if leftover.is_empty() {
            return;
        }
        assert!(Instant::now() < deadline, "{}", leftover.join(", "));
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

fn cycle(first: &mut Option<Vec<u8>>) {
    let hv = Arc::new(Recorder {
        inner: MockHypervisorVm::with_scripted_exits(vec![
            VcpuExitReason::IoPort(IoAccess {
                port: 0x3f8,
                size: 1,
                direction: IoDirection::Write,
                data: 0x5a,
                instruction_len: 1,
            }),
            VcpuExitReason::Halt,
        ]),
        ..Default::default()
    });
    let mut m = cold_boot(hv.clone());
    let net = Arc::new(Nic::default());
    let disk = Arc::new(RamDisk::default());
    let xhci = attach(&mut m, disk.clone(), net.clone());
    let gpu = m.attach_virtio_gpu(DISPLAY).unwrap();
    let keyboard = m.attach_virtio_keyboard().unwrap();
    let tablet = m.attach_virtio_tablet().unwrap();
    m.attach_virtio_rng(Pattern).unwrap();
    for (slot, id, _, _) in DEVICES {
        assert_eq!(reg(&m, cfg(slot)), id);
        map(&m, slot);
    }
    endpoint_io::nvme_rw(&m, base(NvmeSystem));
    endpoint_io::xhci_msi(&m, &xhci, &hv);
    endpoint_io::virtio_io(&m, &hv, &net);
    display(&m);
    setup(&m, VirtioInputKeyboard, 0);
    setup(&m, VirtioInputTablet, 0);
    keyboard.send_key(30, true).unwrap();
    tablet.send_pointer(123, 456, 0).unwrap();
    assert_eq!(receive(&m, VirtioInputKeyboard, 2)[2], 30);
    assert_eq!(
        receive(&m, VirtioInputTablet, 3)[12..16],
        456u32.to_le_bytes()
    );
    setup(&m, VirtioRng, 0);
    assert_eq!(receive(&m, VirtioRng, 1), [0xa5; 8]);

    let serial = m.take_com1().unwrap();
    m.resume().unwrap();
    assert_eq!(
        serial
            .recv_timeout(std::time::Duration::from_secs(1))
            .unwrap(),
        0x5a
    );
    assert_eq!(m.pause().unwrap(), VcpuRunControl::Stop);
    check_ready(&gpu).unwrap();
    let mut saved = Cursor::new(Vec::new());
    let sections = m.save(&mut saved).unwrap();
    for kind in [
        "nvme",
        "xhci",
        "virtio-net",
        "virtio-sound-in",
        "virtio-sound-out",
        "virtio-blk",
        "virtio-gpu",
        "virtio-keyboard",
        "virtio-tablet",
        "virtio-rng",
        "acpi-pm",
        "fw_cfg",
        "isa",
        "applesmc",
        "q35",
    ] {
        assert!(sections.iter().any(|s| s.device_kind == kind), "{kind}");
    }
    write(&m, cfg(VirtioRng) + 4, 0);
    m.memory().write_gpa(Gpa(0x6000), &[0; 16]).unwrap();
    saved.set_position(0);
    m.restore(&mut saved).unwrap();
    check_ready(&gpu).unwrap();
    let mut again = Cursor::new(Vec::new());
    m.save(&mut again).unwrap();
    assert!(
        saved.get_ref() == again.get_ref(),
        "restore changed the snapshot"
    );
    let bytes = saved.into_inner();
    if let Some(reference) = first {
        assert!(reference == &bytes, "cold boot changed the snapshot");
    } else {
        *first = Some(bytes);
    }

    // Observe every installed BAR and port handler without retaining the bus.
    let bus = m.bus().snapshot().unwrap();
    let mmio: Vec<_> = bus
        .mmio()
        .entries()
        .iter()
        .map(|e| Arc::downgrade(&e.handler))
        .collect();
    let ports: Vec<_> = bus
        .io()
        .entries()
        .iter()
        .map(|e| Arc::downgrade(&e.handler))
        .collect();
    assert_eq!(
        bus.mmio()
            .entries()
            .iter()
            .filter(|e| (0xc0000000..0xd0000000).contains(&e.base.0))
            .count(),
        10
    );
    let memory = Arc::downgrade(&m.dma_memory());
    let irq = Arc::downgrade(m.interrupts());
    drop((bus, gpu, xhci));
    drop(m);
    assert!(mmio.iter().all(|w| w.upgrade().is_none()));
    assert!(ports.iter().all(|w| w.upgrade().is_none()));
    assert!(memory.upgrade().is_none() && irq.upgrade().is_none());
    assert!(keyboard.send_key(30, false).is_err());
    assert!(tablet.send_pointer(0, 0, 0).is_err());
    assert_eq!(Arc::strong_count(&net), 1);
    assert_eq!(Arc::strong_count(&disk), 1);
    assert_eq!(Arc::strong_count(&hv), 1);
    assert!(hv.maps.lock().unwrap().is_empty());
    assert_eq!(hv.bells.load(Ordering::SeqCst), 0);
    no_scratch();
}

#[test]
fn full_device_cold_boot_and_restore_100_times() {
    let start = Instant::now();
    let mut first = None;
    for _ in 0..100 {
        cycle(&mut first);
    }
    eprintln!(
        "100/100 in {:?}, {} bytes per snapshot",
        start.elapsed(),
        first.unwrap().len()
    );
}
