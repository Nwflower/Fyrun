//! Q35 endpoint scheduling and block queue locality, without a live hypervisor.
mod common;
use common::virtio_support::*;
use fyrun_devices::{PciSlot, pc::VirtualClock};
use fyrun_hypervisor::MockHypervisorVm;
use fyrun_machine_x86::{Boot, Machine, PlatformOptions, Topology, X86GuestProfile};
use fyrun_types::{VcpuExitReason, VcpuRunControl, VmStateCodec, X86CoreRegs};
use std::{
    thread,
    time::{Duration, Instant},
};

struct Clock {
    start: Instant,
    samples: AtomicUsize,
}
impl VirtualClock for Clock {
    fn now_ns(&self) -> u64 {
        if thread::current().name() == Some("x86-pci") {
            self.samples.fetch_add(1, SeqCst);
        }
        self.start.elapsed().as_nanos() as u64
    }
}
fn until(mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(3);
    while !done() {
        assert!(Instant::now() < end, "worker stalled");
        thread::sleep(Duration::from_millis(1));
    }
}
fn parked(clock: &Clock) {
    // Allow any latched notification to drain before the observation interval.
    until(|| {
        let n = clock.samples.load(SeqCst);
        thread::sleep(Duration::from_millis(20));
        n == clock.samples.load(SeqCst)
    })
}
#[test]
fn idle_worker_parks_and_tracks_pit_mask_and_xhci_run_stop() -> Res<()> {
    let clock = Arc::new(Clock {
        start: Instant::now(),
        samples: AtomicUsize::new(0),
    });
    let hv = Arc::new(MockHypervisorVm::with_scripted_exits(vec![
        VcpuExitReason::Halt,
    ]));
    let t = Topology::new(X86GuestProfile::LinuxGpu.blueprint(2)?, 4 << 20, None)?;
    let mut m = Machine::with_platform(
        t,
        hv.clone(),
        Boot::Manual,
        PlatformOptions {
            clock: clock.clone(),
            ..Default::default()
        },
    )?;
    m.with_cpu(0, |cpu| {
        cpu.set_x86_regs(&X86CoreRegs {
            rflags: 0x202,
            ..Default::default()
        })
    })?;
    let disk = m.attach_virtio_blk(Disk::new(false), ID)?;
    assert!(disk.synchronous());
    let hc = m.attach_xhci()?;
    hc.config_write(4, 2, 6)?;
    m.resume()?;
    until(|| clock.samples.load(SeqCst) > 0);
    parked(&clock);
    assert!(!m.is_stopped());
    let io = |p, v| assert_eq!(m.bus().io_write(p, &[v]), Handled);
    let program = |mode| {
        io(0x43, mode);
        for b in 11932u16.to_le_bytes() {
            io(0x40, b);
        }
    };
    let apic = |offset: u64, v: u32| {
        assert_eq!(
            m.bus()
                .mmio_write(Gpa(0xfec00000 + offset), &v.to_le_bytes()),
            Handled
        )
    };
    apic(0, 0x14);
    apic(16, 0x51);
    program(0x30);
    until(|| hv.take_msi().unwrap().len() == 1);
    parked(&clock);
    assert!(hv.take_msi()?.is_empty());
    program(0x34);
    let mut pulses = 0;
    until(|| {
        for msg in hv.take_msi().unwrap() {
            assert_eq!(msg.data, 0x51);
            pulses += 1;
        }
        pulses >= 3
    });
    apic(16, 0x10051);
    parked(&clock);
    hv.take_msi()?;
    apic(16, 0x51);
    until(|| !hv.take_msi().unwrap().is_empty());
    io(0x43, 0x30);
    parked(&clock);
    let n = clock.samples.load(SeqCst);
    assert_eq!(hc.mmio_write(0x40, &1u32.to_le_bytes()), Handled);
    until(|| clock.samples.load(SeqCst) > n + 4);
    assert_eq!(hc.mmio_write(0x40, &0u32.to_le_bytes()), Handled);
    parked(&clock);
    assert!(!m.is_stopped());
    let (tx, rx) = std::sync::mpsc::channel();
    let join = thread::spawn(move || tx.send(m.pause()).unwrap());
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(3)).unwrap()?,
        VcpuRunControl::Stop
    );
    join.join().unwrap();
    Ok(())
}
fn mq(disk: Arc<Disk>) -> Guest {
    Guest::new(|mem, irq| VirtioPci::block_at(PciSlot::VirtioBlk, mem, irq, 19, disk, ID).unwrap())
}
#[test]
fn queue_local_msix_synchronous_status_reset_and_restore() -> Res<()> {
    let disk = Disk::new(false);
    let g = mq(disk.clone());
    let d = &g.d;
    g.start();
    assert_ne!(d.offered_features() & (1 << 12), 0);
    assert_eq!(read(d, DEVICE + 34, 2), 4);
    d.config_write(0x42, 2, 0x8000)?;
    for i in 0..4u16 {
        let vector = u64::from(i) + 1;
        write(d, 22, 2, i.into());
        write(d, 26, 2, vector);
        let address = 0xfee00000 + (u64::from(i) << 12);
        write(d, TABLE + 16 * vector, 8, address);
        write(d, TABLE + 16 * vector + 8, 4, 0x40 + vector);
        assert_eq!(g.submit(i, &[0; 16], 4097), vec![0; 4097]);
        assert_eq!(
            g.irq.msgs.lock().unwrap().pop(),
            Some(MsiMessage {
                address,
                data: 0x40 + vector as u32
            })
        );
    }
    disk.flush_error.store(true, SeqCst);
    assert_eq!(g.submit(3, &words(&[4, 0, 0, 0]), 1), [1]);
    d.quiesce()?;
    let mut bytes = Vec::new();
    d.save_to(&mut bytes)?;
    assert!(d.reset().is_err());
    d.resume()?;
    d.reset()?;
    assert_eq!(read(d, 20, 1), 0);
    assert!(d.take_reset_error()?.is_none());
    d.quiesce()?;
    d.load_from(1, &mut &bytes[..])?;
    d.resume()?;
    assert_eq!(g.submit(3, &[0; 16], 513), vec![0; 513]);
    Ok(())
}
#[test]
fn legacy_single_queue_restore_rejects_unnegotiated_extra_rings() -> Res<()> {
    let old = Guest::block(Disk::new(false));
    old.start();
    old.d.quiesce()?;
    let mut bytes = Vec::new();
    old.d.save_to(&mut bytes)?;
    let g = mq(Disk::new(false));
    g.d.quiesce()?;
    g.d.load_from(1, &mut &bytes[..])?;
    g.d.resume()?;
    assert!(g.d.notify(1).is_err());
    assert_eq!(g.submit(0, &[0; 16], 513), vec![0; 513]);
    Ok(())
}

#[test]
fn enabling_bus_master_drains_a_kick_while_dma_was_disabled() -> Res<()> {
    let g = mq(Disk::new(false));
    g.start();
    g.d.config_write(4, 2, 2)?;
    g.put(0x10000, &[0; 16]);
    g.desc(base(1), 0x10000, 16, 1, 1);
    g.desc(base(1) + 16, 0x11000, 513, 2, 0);
    g.post(1, 0);
    g.kick(1);
    assert_eq!(g.idx(used(1)), 0);
    g.d.config_write(4, 2, 6)?;
    assert_eq!(g.idx(used(1)), 1);
    assert_eq!(g.len(1, 0), 513);
    Ok(())
}
