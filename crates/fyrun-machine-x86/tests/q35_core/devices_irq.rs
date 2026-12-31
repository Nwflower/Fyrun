use crate::common::{recorder::Recorder, *};
use fyrun_gpu_reims::{MockEvent, MockReimsGpuBackend as Mock};
use fyrun_machine_x86::{Boot, DoorbellOptions, Machine, Topology, X86GuestProfile};
use fyrun_types::{
    BusAccessResult::*, DiskFormat, DisplayMode, Gpa, GuestArch, MsiMessage, NotifierHandle,
    ReimsGpuConfig, SharedPoolSlice,
};
use std::{
    io::Cursor,
    sync::{Arc, atomic::Ordering::SeqCst},
};

const APIC: u64 = 0xfec00000;
fn wire(m: &Machine) {
    write(m, APIC, 0x36);
    write(m, APIC + 16, 0x8051);
}
fn remote(m: &Machine) -> bool {
    read(m, APIC + 16) & 0x4000 != 0
}

#[test]
fn shared_level_remote_irr_reprogram_eoi() {
    let hv = Arc::new(Recorder::default());
    let m = Machine::new(topology(1), hv.clone(), Boot::Manual).unwrap();
    let a = m.interrupts().source(32).unwrap();
    let b = m.interrupts().source(33).unwrap();
    a.set_gsi_level(19, true).unwrap();
    wire(&m);
    b.set_gsi_level(19, true).unwrap();
    a.set_gsi_level(19, false).unwrap();
    assert!(remote(&m));
    assert_eq!(
        *hv.msgs.lock().unwrap(),
        [MsiMessage {
            address: 0xfee00000,
            data: 0xc051
        }]
    );
    write(&m, APIC + 16, 0x8052);
    m.interrupts().eoi(0x52).unwrap();
    assert_eq!(hv.msgs.lock().unwrap().len(), 1);
    m.interrupts().eoi(0x51).unwrap();
    assert!(remote(&m));
    assert_eq!(hv.msgs.lock().unwrap()[1].data, 0xc052);
    b.set_gsi_level(19, false).unwrap();
    m.interrupts().eoi(0x52).unwrap();
    assert!(!remote(&m));
    assert_eq!(hv.msgs.lock().unwrap().len(), 2);
}

#[test]
fn msi_failure_is_terminal_and_never_sets_remote_irr() {
    let hv = Arc::new(Recorder::default());
    let mut m = Machine::new(topology(2), hv.clone(), Boot::Manual).unwrap();
    wire(&m);
    hv.fail.store(true, SeqCst);
    assert!(
        m.interrupts()
            .source(32)
            .unwrap()
            .set_gsi_level(19, true)
            .is_err()
    );
    assert!(!remote(&m));
    assert!(m.terminal().is_err());
    assert!(m.resume().is_err());
    assert!(m.close().is_err());
}

#[test]
fn nvme_doorbell_keeps_msi_error_and_cancels_both_runners() {
    use fyrun_types::{IoDirection, MmioAccess, VcpuExitReason, VmmError};
    let disk = Disk::new(false);
    let submit = VcpuExitReason::Mmio(MmioAccess {
        gpa: Gpa(BAR + 0x1000),
        size: 4,
        direction: IoDirection::Write,
        data: 1,
        instruction_len: 3,
    });
    let hv = Arc::new(Recorder {
        inner: fyrun_hypervisor::MockHypervisorVm::with_scripted_exits(vec![submit]),
        ..Recorder::default()
    });
    let mut m = Machine::new(topology(2), hv.clone(), Boot::Manual).unwrap();
    disk.attach(&mut m, DiskFormat::RawSparse);
    wire(&m);
    for (o, v) in [
        (0x24, 0x30003),
        (0x28, 0x1000),
        (0x30, 0x2000),
        (0x14, 0x460001),
    ] {
        write(&m, BAR + o, v);
    }
    let mut identify = [0u32; 16];
    identify[0] = 6;
    identify[6] = 0x5000;
    identify[10] = 1;
    m.memory()
        .write_gpa(Gpa(0x1000), identify.map(u32::to_le_bytes).as_flattened())
        .unwrap();
    hv.fail.store(true, SeqCst);
    m.resume().unwrap();
    assert_eq!(m.join(), Err(VmmError::Device("MSI failed".into())));
    assert_eq!(hv.cancelled.load(SeqCst), 3);
    assert!(!remote(&m));
    assert!(m.close().is_err());
}

#[test]
fn cascade_needs_both_eois() {
    let m = Machine::new(topology(1), Arc::new(Recorder::default()), Boot::Manual).unwrap();
    let out = |port, v| assert_eq!(m.bus().io_write(port, &[v]), Handled);
    for (base, vec, icw3, mask) in [(0x20, 0x20, 4, 0xfb), (0xa0, 0x28, 2, 0xf7)] {
        out(base, 0x11);
        for v in [vec, icw3, 1, mask] {
            out(base + 1, v)
        }
    }
    let s = m.interrupts().source(35).unwrap();
    s.set_gsi_level(11, true).unwrap();
    assert_eq!(m.interrupts().acknowledge_pic().unwrap(), Some(0x2b));
    s.set_gsi_level(11, false).unwrap();
    s.set_gsi_level(11, true).unwrap();
    out(0xa0, 0x20);
    assert!(!m.interrupts().pending_pic().unwrap());
    out(0x20, 0x20);
    assert_eq!(m.interrupts().acknowledge_pic().unwrap(), Some(0x2b));
}

#[test]
fn raw_and_qcow_prp_read_over_intx() {
    for format in [DiskFormat::RawSparse, DiskFormat::Qcow2V3] {
        let disk = Disk::new(format == DiskFormat::Qcow2V3);
        let hv = Arc::new(Recorder::default());
        let mut m = Machine::new(topology(1), hv.clone(), Boot::Manual).unwrap();
        disk.attach(&mut m, format);
        wire(&m);
        for (off, v) in [
            (0x24, 0x30003),
            (0x28, 0x1000),
            (0x30, 0x2000),
            (0x14, 0x460001),
        ] {
            write(&m, BAR + off, v)
        }
        for (sq, cq, n, op, addr, a, b) in [
            (0x1000, 0x2000, 1, 5, 0x4000, 0x30001, 3),
            (0x1000, 0x2000, 2, 1, 0x3000, 0x30001, 0x10001),
            (0x3000, 0x4000, 1, 2, 0x5f00, 0, 0),
        ] {
            let io = sq == 0x3000;
            let mut cmd = [0u32; 16];
            cmd[0] = op | (n << 16);
            cmd[1] = io.into();
            cmd[6] = addr;
            cmd[8] = 0x8000;
            cmd[10] = a;
            cmd[11] = b;
            m.memory()
                .write_gpa(
                    Gpa(sq + 64 * u64::from(n - 1)),
                    cmd.map(u32::to_le_bytes).as_flattened(),
                )
                .unwrap();
            let bell = BAR + if io { 0x1008 } else { 0x1000 };
            write(&m, bell, n);
            assert!(remote(&m));
            assert_eq!(
                m.memory()
                    .load_u16_atomic(Gpa(cq + 16 * u64::from(n - 1) + 14))
                    .unwrap(),
                1
            );
            write(&m, bell + 4, n);
            m.interrupts().eoi(0x51).unwrap();
            assert!(!remote(&m));
        }
        for addr in [0x5f00, 0x8000] {
            let mut data = [0; 256];
            m.memory().read_gpa(Gpa(addr), &mut data).unwrap();
            assert_eq!(data, [0x5a; 256]);
        }
        assert_eq!(hv.msgs.lock().unwrap().len(), 3);
        m.close().unwrap()
    }
}

#[test]
fn graphics_transport_pool_doorbell_and_snapshot_serial() {
    for opt_in in [false, true] {
        let disk = Disk::new(false);
        let hv = Arc::new(Recorder {
            inner: fyrun_hypervisor::MockHypervisorVm::with_scripted_exits(vec![
                fyrun_types::VcpuExitReason::IoPort(fyrun_types::IoAccess {
                    port: 0x99,
                    size: 1,
                    direction: fyrun_types::IoDirection::Read,
                    data: 0,
                    instruction_len: 1,
                }),
            ]),
            ..Default::default()
        });
        let pool = SharedPoolSlice {
            gpa: Gpa(8 << 30),
            length: 2 << 20,
        };
        let t = Topology::new(
            X86GuestProfile::LinuxGpu.blueprint(1).unwrap(),
            2 << 20,
            Some(pool),
        )
        .unwrap();
        let mut m = Machine::new(t, hv.clone(), Boot::Manual).unwrap();
        let cfg = ReimsGpuConfig {
            guest_arch: GuestArch::X86_64,
            displays: vec![DisplayMode {
                width: 640,
                height: 480,
                refresh_hz: 60,
            }],
            pool_base: pool.gpa,
            pool_size: pool.length,
            enable_dirty_scanout_watch: false,
            enable_route_doorbell: true,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = NotifierHandle::Mock(12);
        m.attach_gpu(
            cfg,
            DoorbellOptions {
                control: Some(handle),
                allow_unique_match_control: opt_in,
            },
            Box::new(move |host| {
                let mock = Arc::new(Mock::new(host, true, (pool.gpa, pool.length))?);
                tx.send(mock.clone()).unwrap();
                Ok(mock)
            }),
        )
        .unwrap();
        let mock = rx.recv().unwrap();
        assert_eq!(mock.events().contains(&MockEvent::Control(handle)), opt_in);
        let reg = 0x91000000;
        let cfg = 0xe0020000;
        for (off, v) in [
            (0x10, reg as u32),
            (0x18, 0x40000000),
            (0x20, 0x90000000),
            (0x24, 0x80000000),
            (4, 6),
        ] {
            write(&m, cfg + off, v)
        }
        assert_eq!(hv.bells.load(SeqCst), usize::from(opt_in));
        if opt_in {
            write(&m, reg + Mock::OPEN, 1);
            for g in [0x40000000, 0x80000000] {
                m.memory().write_gpa(Gpa(g), &[5]).unwrap()
            }
            write(&m, 0x90000000, 2);
            assert!(mock.events().contains(&MockEvent::Page(0, 2)));
            for (off, v) in [(0x800, 0xfee00000), (0x808, 0x59), (0x80c, 0)] {
                write(&m, reg + off, v)
            }
            write(&m, cfg + 0x40, 0x80000000);
            write(&m, reg + Mock::INTERRUPT, 1);
            assert_eq!(hv.msgs.lock().unwrap()[0].data, 0x59);
            // SAFETY: Installed mock owns the fresh page-aligned piece until removal acknowledgement.
            unsafe { mock.request_pool(pool.gpa, 65536).unwrap() };
            m.flush_gpu_pool().unwrap();
            m.memory().write_gpa(pool.gpa, &[7]).unwrap();
            mock.host().pool_remove(pool.gpa, 65536);
            m.flush_gpu_pool().unwrap();
            assert!(mock.events().contains(&MockEvent::Removed(pool.gpa)));
            let mut stream = Cursor::new(Vec::new());
            let sections = m.save(&mut stream).unwrap();
            assert!(
                sections
                    .iter()
                    .any(|s| s.device_kind == "reims-graphics-pci")
            );
            m.memory().write_gpa(Gpa(0x40000000), &[0]).unwrap();
            // Drop one byte of the opaque backend tail but keep framing valid.
            // The transport has already restored BAR2 when the mock rejects it.
            let gpu = sections.last().unwrap();
            assert_eq!(gpu.device_kind, "reims-graphics-pci");
            let mut truncated = stream.get_ref().clone();
            let footer = truncated.len() - 8;
            let length = footer - gpu.payload_len as usize - 8;
            truncated[length..length + 8].copy_from_slice(&(gpu.payload_len - 1).to_le_bytes());
            truncated.remove(footer - 1);
            let err = m.restore(&mut Cursor::new(truncated)).unwrap_err();
            assert!(!err.to_string().contains("rollback failed"), "{err}");
            let mut bar = [1];
            m.memory().read_gpa(Gpa(0x40000000), &mut bar).unwrap();
            assert_eq!(bar, [0]);
            assert!(mock.events().contains(&MockEvent::Load));
            write(&m, cfg + 4, 0);
            stream.set_position(0);
            m.restore(&mut stream).unwrap();
            let mut b = [0];
            m.memory().read_gpa(Gpa(0x40000000), &mut b).unwrap();
            assert_eq!(b, [5]);
            assert_eq!(read(&m, cfg + 4) & 6, 6);
            assert!(mock.events().contains(&MockEvent::Load));
        }
        // BAR5 reserves its address even when the display is closed and
        // guest sizing reads temporarily show the BAR mask.
        write(&m, reg + Mock::OPEN, 0);
        disk.attach(&mut m, DiskFormat::RawSparse);
        write(&m, cfg + 0x24, u32::MAX);
        assert_eq!(read(&m, cfg + 0x24), 0xf000_0008);
        for target in [0x4000_0000u32, 0x8000_0000, 0x9100_0000] {
            assert_eq!(
                m.bus().mmio_write(Gpa(NVME + 16), &target.to_le_bytes()),
                Fault
            );
            assert_eq!(read(&m, NVME + 16), BAR as u32 | 4);
        }
        write(&m, cfg + 0x24, 0x8000_0000);
        assert_eq!(
            m.bus()
                .mmio_write(Gpa(cfg + 0x24), &(BAR as u32).to_le_bytes()),
            Fault
        );
        assert_eq!(read(&m, cfg + 0x24), 0x8000_0008);
        write(&m, reg + Mock::OPEN, 1);
        m.memory().write_gpa(Gpa(0x8000_0000), &[1]).unwrap();
        if opt_in {
            m.close().unwrap();
        } else {
            async_gpu_failure(m, &mock, pool.gpa);
        }
        assert!(hv.maps.lock().unwrap().is_empty());
        assert_eq!(hv.bells.load(SeqCst), 0);
    }
}

#[test]
fn switching_to_edge_drops_remote_irr_without_fabricating_an_edge() {
    let hv = Arc::new(Recorder::default());
    let m = Machine::new(topology(1), hv.clone(), Boot::Manual).unwrap();
    let source = m.interrupts().source(32).unwrap();
    wire(&m);
    source.set_gsi_level(19, true).unwrap();
    assert!(remote(&m));
    write(&m, APIC + 16, 0x52);
    assert!(!remote(&m));
    m.interrupts().eoi(0x51).unwrap();
    assert_eq!(hv.msgs.lock().unwrap().len(), 1);
    source.set_gsi_level(19, false).unwrap();
    source.set_gsi_level(19, true).unwrap();
    assert_eq!(hv.msgs.lock().unwrap()[1].data, 0x52);
    assert!(!remote(&m));
}

// Keep the vCPU inside a single exit. A pool failure must cancel it without
// waiting for another MMIO exit or relying on join's final health check.
fn async_gpu_failure(mut m: Machine, mock: &Mock, gpa: Gpa) {
    use fyrun_types::{BusAccessResult, IoPortHandler};
    use std::{
        sync::{Mutex, mpsc},
        time::{Duration, Instant},
    };
    struct Blocked(mpsc::Sender<()>, Mutex<mpsc::Receiver<()>>);
    impl IoPortHandler for Blocked {
        fn io_read(&self, _: u16, d: &mut [u8]) -> BusAccessResult {
            self.0.send(()).unwrap();
            self.1
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(4))
                .unwrap();
            d.fill(0);
            Handled
        }
        fn io_write(&self, _: u16, _: &[u8]) -> BusAccessResult {
            Unmapped
        }
    }
    let (entered, wait) = mpsc::channel();
    let (release, rx) = mpsc::channel();
    m.bus()
        .register_io(0x99, 1, Arc::new(Blocked(entered, Mutex::new(rx))))
        .unwrap();
    m.resume().unwrap();
    wait.recv_timeout(Duration::from_secs(2)).unwrap();
    mock.host().pool_remove(gpa, 65536);
    let deadline = Instant::now() + Duration::from_secs(2);
    while !m.is_stopped() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    let result = m.terminal();
    release.send(()).unwrap();
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("unknown GPU pool remove")
    );
    assert!(m.close().is_err());
}
