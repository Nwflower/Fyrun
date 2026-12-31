#![cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod common;
use common::*;
use fyrun_types::{ExitCompletion as Done, VcpuExitReason as Exit, *};
use std::{
    fs::File,
    io::{Read, Write},
    os::fd::{AsRawFd, FromRawFd},
    sync::{
        atomic::{AtomicUsize, Ordering::SeqCst},
        mpsc,
    },
    thread,
    time::Duration,
};

unsafe extern "C" {
    fn eventfd(initial: u32, flags: i32) -> i32;
}
fn event() -> File {
    // SAFETY: eventfd takes two integer arguments. Nonblocking, close on exec.
    let fd = unsafe { eventfd(0, 0x80800) };
    assert!(fd >= 0);
    // SAFETY: Successful eventfd creates a new unique descriptor.
    unsafe { File::from_raw_fd(fd) }
}
fn notifier(f: &File) -> NotifierHandle {
    NotifierHandle::LinuxEventFd(f.as_raw_fd())
}
fn drain(f: &mut File) -> u64 {
    let mut n = [0; 8];
    f.read_exact(&mut n).unwrap();
    u64::from_ne_bytes(n)
}

#[test]
fn sticky_kicks_and_concurrent_entry() {
    const ROUNDS: usize = 1500;
    let mut m = Machine::new(&[0xe6, 0xe9, 0xeb, 0xfc]);
    let cancel = m.cpu.canceller.clone();
    cancel.cancel().unwrap();
    run(&mut m.cpu, |e| {
        assert_eq!(e, Exit::Canceled);
        STOP
    });
    let count = AtomicUsize::new(0);
    let (send, recv) = mpsc::sync_channel(0);
    let cpu = &mut m.cpu.vcpu;
    thread::scope(|scope| {
        let c = cancel.clone();
        scope.spawn(move || {
            for _ in 0..ROUNDS {
                recv.recv_timeout(Duration::from_secs(5)).unwrap();
                c.cancel().unwrap();
            }
        });
        let (finish, watch) = mpsc::channel::<()>();
        let c = cancel.clone();
        scope.spawn(move || {
            if watch.recv_timeout(Duration::from_secs(15)) == Err(mpsc::RecvTimeoutError::Timeout) {
                c.cancel().unwrap();
                panic!("lost kick");
            }
        });
        let _guard = finish;
        for round in 0..ROUNDS {
            // No new kick can be issued until we see a genuine guest exit.
            assert_eq!(
                cpu.run(&Handler(|e| {
                    assert!(matches!(e, Exit::IoPort(_)), "spurious exit: {e:?}");
                    STOP
                }))
                .unwrap(),
                VcpuRunControl::Stop
            );
            send.send(()).unwrap();
            assert_eq!(
                cpu.run(&Handler(|e| match e {
                    Exit::IoPort(_) => Done::Continue,
                    Exit::Canceled => {
                        assert_eq!(count.fetch_add(1, SeqCst), round);
                        STOP
                    }
                    _ => panic!("{e:?}"),
                }))
                .unwrap(),
                VcpuRunControl::Stop
            );
        }
    });
    assert_eq!(count.load(SeqCst), ROUNDS);
    run(&mut m.cpu, |e| {
        assert!(matches!(e, Exit::IoPort(_)));
        STOP
    });
    drop(m);
    cancel.cancel().unwrap();
    println!("{ROUNDS} kicks, {ROUNDS} canceled exits, 0 spurious");
}

#[test]
fn cancel_a_blocked_hlt() {
    let mut m = Machine::new(&[0xe6, 0xe9, 0xfa, 0xf4]);
    let c = m.cpu.canceller.clone();
    let (sent, ready) = mpsc::sync_channel(0);
    thread::scope(|scope| {
        scope.spawn(move || {
            ready.recv_timeout(Duration::from_secs(5)).unwrap();
            thread::sleep(Duration::from_millis(40));
            c.cancel().unwrap();
        });
        run(&mut m.cpu, |e| match e {
            Exit::IoPort(_) => {
                sent.send(()).unwrap();
                Done::Continue
            }
            Exit::Canceled => STOP,
            _ => panic!("{e:?}"),
        });
    });
    assert_eq!(m.cpu.vcpu.get_x86_regs().unwrap().rip, 0x1004);
}

#[test]
fn wildcard_and_matched_doorbells() {
    // mov byte [8000],1; mov byte [9000],2; mov byte [9000],3; out e9,al
    let mut m = Machine::new(&[
        0xc6, 6, 0, 0x80, 1, 0xc6, 6, 0, 0x90, 2, 0xc6, 6, 0, 0x90, 3, 0xe6, 0xe9,
    ]);
    let mut a = event();
    let mut b = event();
    let wildcard = DoorbellMatch {
        gpa: Gpa(0x8000),
        length: 0,
        match_value: None,
    };
    let matched = DoorbellMatch {
        gpa: Gpa(0x9000),
        length: 1,
        match_value: Some(2),
    };
    let vm = &m.vm;
    assert!(
        vm.register_doorbell(
            DoorbellMatch {
                length: 3,
                ..wildcard
            },
            notifier(&a)
        )
        .is_err()
    );
    assert!(
        vm.register_doorbell(matched, NotifierHandle::LinuxEventFd(-1))
            .is_err()
    );
    let first = vm
        .register_doorbell(wildcard, notifier(&a))
        .unwrap()
        .unwrap();
    assert!(matches!(
        vm.register_doorbell(wildcard, notifier(&b)),
        Err(VmmError::InvalidConfig(_))
    ));
    let second = vm
        .register_doorbell(matched, notifier(&b))
        .unwrap()
        .unwrap();
    run(&mut m.cpu, |e| {
        let Exit::Mmio(x) = e else { panic!("{e:?}") };
        assert_eq!((x.gpa, x.data), (Gpa(0x9000), 3));
        STOP
    });
    run(&mut m.cpu, |e| {
        assert!(matches!(e, Exit::IoPort(_)));
        STOP
    });
    assert_eq!((drain(&mut a), drain(&mut b)), (1, 1));
    drop(a);
    vm.unregister_doorbell(first).unwrap();
    assert!(vm.unregister_doorbell(first).is_err());
    vm.unregister_doorbell(second).unwrap();
    let mut r = m.cpu.vcpu.get_x86_regs().unwrap();
    r.rip = 0x1000;
    m.cpu.vcpu.set_x86_regs(&r).unwrap();
    for expected in [(Gpa(0x8000), 1), (Gpa(0x9000), 2)] {
        run(&mut m.cpu, |e| {
            let Exit::Mmio(x) = e else { panic!("{e:?}") };
            assert_eq!((x.gpa, x.data), expected);
            STOP
        });
    }
}

const MSI: MsiMessage = MsiMessage {
    address: 0xfee0_0000,
    data: 0x41,
};
fn irq_guest() -> Machine {
    let mut m = Machine::configured(
        &[0xfb, 0x90, 0xeb, 0xfe],
        VmConfig {
            enable_x2apic: true,
            ..config()
        },
    );
    let mut s = m.cpu.vcpu.get_x86_sregs().unwrap();
    s.apic_base |= 0x400;
    m.cpu.vcpu.set_x86_sregs(&s).unwrap();
    let mut lapic = m.cpu.vcpu.get_lapic_state().unwrap();
    lapic[0xf0..0xf4].copy_from_slice(&0x1ffu32.to_le_bytes());
    m.cpu.vcpu.set_lapic_state(&lapic).unwrap();
    m
}
fn delivered(m: &mut Machine) {
    run(&mut m.cpu, |exit| {
        let Exit::IoPort(a) = exit else {
            panic!("{exit:?}")
        };
        assert_eq!((a.port, a.data), (0xe9, 0x41));
        STOP
    });
}

#[test]
fn direct_msi_enters_guest_handler() {
    let mut m = irq_guest();
    assert!(
        m.vm.signal_msi(MsiMessage {
            address: 0x1000,
            ..MSI
        })
        .is_err()
    );
    m.vm.signal_msi(MSI).unwrap();
    delivered(&mut m);
}

#[test]
fn irqfd_msi_and_pin_routes_enter_guest_handler() {
    for route in [
        GsiRoute {
            gsi: 24,
            target: GsiTarget::Msi(MSI),
        },
        GsiRoute {
            gsi: 7,
            target: GsiTarget::IoapicPin {
                pin: 7,
                vector: 0x41,
                level_triggered: true,
            },
        },
    ] {
        let mut m = irq_guest();
        let mut f = event();
        assert!(m.vm.set_gsi_routes(&[route, route]).is_err());
        assert!(
            m.vm.set_gsi_routes(&[GsiRoute {
                gsi: u32::MAX,
                ..route
            }])
            .is_err()
        );
        m.vm.set_gsi_routes(&[route]).unwrap();
        assert!(
            m.vm.register_irqfd(route.gsi, NotifierHandle::Mock(0))
                .is_err()
        );
        let t =
            m.vm.register_irqfd(route.gsi, notifier(&f))
                .unwrap()
                .unwrap();
        f.write_all(&1u64.to_ne_bytes()).unwrap();
        delivered(&mut m);
        if route.gsi == 7 {
            run(&mut m.cpu, |e| {
                assert_eq!(e, Exit::IoapicEoi { vector: 0x41 });
                STOP
            });
        }
        drop(f);
        m.vm.unregister_irqfd(t).unwrap();
        assert!(m.vm.unregister_irqfd(t).is_err());
    }
}

#[test]
fn split_irqchip_falls_back_to_userspace_resampling() {
    use fyrun_hypervisor_kvm::{HypervisorVm, KvmVm, ioapic_route};
    let vm = KvmVm::new(VmConfig {
        vcpu_count: 2,
        ..config()
    })
    .unwrap();
    vm.set_gsi_routes(&[ioapic_route(7, 0x41, true, 1).unwrap()])
        .unwrap();
    let (trigger, resample) = (event(), event());
    assert!(vm.caps().split_irqchip);
    assert_eq!(
        vm.register_resampling_irqfd(7, notifier(&trigger), notifier(&resample)),
        Ok(None)
    );
    // The fallback must leave the trigger available for ordinary irqfd.
    let token = vm.register_irqfd(7, notifier(&trigger)).unwrap().unwrap();
    drop((trigger, resample));
    vm.unregister_irqfd(token).unwrap();
    assert!(vm.unregister_irqfd(token).is_err());
}
