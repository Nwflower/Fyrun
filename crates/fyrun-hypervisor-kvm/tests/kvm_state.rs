#![cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod common;
use common::*;
use fyrun_hypervisor_kvm::{HypervisorFactory, KvmFactory};
use fyrun_types::{
    ExitCompletion as Done, VcpuExitReason as Exit, X86PendingEvent as Event,
    X86VcpuRunState as State, *,
};
use std::{
    sync::atomic::{AtomicBool, Ordering::Relaxed},
    thread,
};

#[test]
fn vm_validation() {
    for cfg in [
        VmConfig {
            arch: GuestArch::Arm64,
            ..config()
        },
        VmConfig {
            vcpu_count: 0,
            ..config()
        },
    ] {
        assert!(KvmFactory.create_vm(cfg).is_err());
    }
    let m = Machine::configured(
        &[],
        VmConfig {
            enable_x2apic: true,
            ..config()
        },
    );
    assert!(m.vm.create_vcpu(1).is_err());
    assert!(m.vm.create_vcpu(0).is_err());
    assert!(matches!(m.vm.reset(), Err(VmmError::Unsupported(_))));
}

#[test]
fn registers_descriptors_and_xcr0() {
    let mut m = Machine::new(&[]);
    let cpu = &mut m.cpu.vcpu;
    let mut r = X86CoreRegs {
        rax: 12,
        rsp: 0x4000,
        rbp: 0x1133,
        r15: 0x123456789,
        rip: 0x800,
        rflags: 0x201,
        ..Default::default()
    };
    cpu.set_x86_regs(&r).unwrap();
    r.rflags |= 2;
    assert_eq!(cpu.get_x86_regs().unwrap(), r);
    let mut s = cpu.get_x86_sregs().unwrap();
    s.cr2 = 0xdeadbeef;
    s.gdtr.base = 0x789;
    s.idtr.limit = 0xff;
    s.fs = X86SegmentReg {
        base: 0x9000,
        selector: 0x900,
        limit: u32::MAX,
        attributes: 0xd0f3,
    };
    s.xcr0 = 3;
    cpu.set_x86_sregs(&s).unwrap();
    assert_eq!(cpu.get_x86_sregs().unwrap(), s);
    assert!(
        cpu.set_x86_sregs(&X86SpecialRegs {
            xcr0: 0,
            cr2: 0,
            ..s
        })
        .is_err()
    );
    assert_eq!(cpu.get_x86_sregs().unwrap(), s);
}

#[test]
fn msrs_xsave_lapic_mp() {
    let mut m = Machine::new(&[]);
    let v = &mut m.cpu.vcpu;
    let entry = MsrEntry {
        index: 0x174,
        value: 0x10,
    };
    v.set_msrs(&[entry]).unwrap();
    assert_eq!(v.get_msrs(&[entry.index]).unwrap(), [entry]);
    assert!(
        v.get_msrs(&[entry.index, 0xdeadbeef])
            .unwrap_err()
            .to_string()
            .contains("0xdeadbeef")
    );
    let x = v.get_xsave().unwrap();
    assert!(x.len() >= 4096);
    assert!(v.set_xsave(&x[..4095]).is_err());
    v.set_xsave(&x).unwrap();
    assert_eq!(v.get_xsave().unwrap(), x);
    let mut l = v.get_lapic_state().unwrap();
    assert_eq!(l.len(), 1024);
    assert!(v.set_lapic_state(&l[..1023]).is_err());
    l[0x80] = 0x20;
    v.set_lapic_state(&l).unwrap();
    assert_eq!(v.get_lapic_state().unwrap()[0x80], 0x20);
    for state in [
        State::WaitForInit,
        State::WaitForSipi,
        State::Halted,
        State::Runnable,
    ] {
        v.set_run_state(state).unwrap();
        assert_eq!(v.get_run_state().unwrap(), state);
    }
}

#[test]
fn events_and_page_fault_payload() {
    let mut m = Machine::new(&[]);
    let v = &mut m.cpu.vcpu;
    for e in [
        Event::Interrupt { vector: 0x42 },
        Event::Nmi,
        Event::Exception {
            vector: 13,
            error_code: Some(0),
            payload: 0,
        },
        Event::Exception {
            vector: 14,
            error_code: Some(2),
            payload: 0xface1000,
        },
        Event::None,
    ] {
        v.set_pending_event(e).unwrap();
        assert_eq!(v.get_pending_event().unwrap(), e);
    }
    assert_eq!(v.get_x86_sregs().unwrap().cr2, 0xface1000);
}

#[test]
fn window_injects_real_irq() {
    let mut m = Machine::new(&[0xfb, 0x90, 0xeb, 0xfe]);
    m.cpu.vcpu.request_interrupt_window(true).unwrap();
    let window = AtomicBool::new(false);
    run(&mut m.cpu, |exit| match exit {
        Exit::InterruptWindow => {
            assert!(!window.swap(true, Relaxed));
            Done::InjectInterrupt { vector: 0x41 }
        }
        Exit::IoPort(a) => {
            assert!(window.load(Relaxed));
            assert_eq!((a.port, a.data), (0xe9, 0x41));
            STOP
        }
        _ => panic!("{exit:?}"),
    });
}

#[test]
fn two_cpus_cpuid_policy_and_apic_ids() {
    // CPUID(1) EBX >> 24, CPUID(0x8000001e) EAX, then a policy byte.
    let mut m = Machine::configured(
        &[
            0x66, 0xb8, 1, 0, 0, 0, 0x0f, 0xa2, 0x66, 0xc1, 0xeb, 24, 0x89, 0xd8, 0xe6, 0xe9, 0x66,
            0xb8, 0x1e, 0, 0, 0x80, 0x0f, 0xa2, 0x66, 0xe7, 0xeb, 0x66, 0xb8, 0x10, 0, 0, 0x40,
            0x0f, 0xa2, 0xe6, 0xea,
        ],
        VmConfig {
            vcpu_count: 2,
            cpuid_policy: vec![
                CpuidEntry {
                    leaf: 0x8000_001e,
                    eax: u32::MAX,
                    ..Default::default()
                },
                CpuidEntry {
                    leaf: 0x40000010,
                    eax: 0x77,
                    ..Default::default()
                },
            ],
            ..config()
        },
    );
    let mut ap = Machine::cpu(&*m.vm, 1);
    thread::scope(|s| {
        for cpu in [&mut m.cpu, &mut ap] {
            s.spawn(move || {
                let id = cpu.vcpu.vcpu_id();
                assert_eq!(id, cpu.canceller.vcpu_id());
                let seen = std::sync::atomic::AtomicUsize::new(0);
                run(cpu, |exit| {
                    let Exit::IoPort(a) = exit else {
                        panic!("{exit:?}")
                    };
                    match seen.fetch_add(1, Relaxed) {
                        0 => assert_eq!((a.port, a.data), (0xe9, id)),
                        1 => assert_eq!((a.port, a.size, a.data), (0xeb, 4, id)),
                        _ => {
                            assert_eq!((a.port, a.data), (0xea, 0x77));
                            return STOP;
                        }
                    }
                    Done::Continue
                });
            });
        }
    });
}

#[test]
fn intercept_unknown_rdmsr() {
    let mut m = Machine::configured(
        &[
            0x66, 0xb9, 0xef, 0xbe, 0xad, 0xde, 0x0f, 0x32, 0x66, 0xe7, 0xe9,
        ],
        VmConfig {
            intercept_msr_gp: true,
            ..config()
        },
    );
    run(&mut m.cpu, |exit| match exit {
        Exit::Msr(a) => {
            assert_eq!((a.index, a.is_write), (0xdeadbeef, false));
            Done::MsrRead { value: 0xfeedcafe }
        }
        Exit::IoPort(a) => {
            assert_eq!(a.data, 0xfeedcafe);
            STOP
        }
        _ => panic!("{exit:?}"),
    });
}
