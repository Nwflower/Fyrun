#![cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod common;
use common::*;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use vmm_contracts::{
    ExitCompletion as Done,
    IoDirection::{Read, Write},
    VcpuExitReason as Exit, *,
};

#[test]
fn port_widths_control_and_read_retry() {
    // in/out al, ax, eax
    let mut m = Machine::new(&[
        0xe4, 0x80, 0xe6, 0x81, 0xe5, 0x80, 0xe7, 0x81, 0x66, 0xe5, 0x80, 0x66, 0xe7, 0x81,
    ]);
    let cpu = &mut m.cpu;
    run(cpu, |e| {
        assert!(matches!(
            e,
            Exit::IoPort(IoAccess {
                direction: Read,
                ..
            })
        ));
        STOP
    });
    assert_eq!(cpu.vcpu.get_x86_regs().unwrap().rip, 0x1000);
    assert!(cpu.vcpu.quiesce_pending_exit().is_err());
    cpu.canceller.cancel().unwrap();
    run(cpu, |e| {
        assert_eq!(e, Exit::Canceled);
        STOP
    });
    assert!(cpu.vcpu.run(&Handler(|_| Done::Continue)).is_err());
    for (size, want, rip) in [
        (1, 0xef, 0x1004),
        (2, 0xcdef, 0x1008),
        (4, 0x89abcdef, 0x100e),
    ] {
        assert!(
            cpu.vcpu
                .run(&Handler(|e| match e {
                    Exit::IoPort(a) if a.direction == Read => {
                        assert_eq!((a.port, a.size), (0x80, size));
                        Done::IoRead { value: 0x89abcdef }
                    }
                    Exit::IoPort(_) => Done::IoRead { value: 0 },
                    _ => panic!("{e:?}"),
                }))
                .is_err()
        );
        run(cpu, |e| {
            let Exit::IoPort(a) = e else { panic!("{e:?}") };
            assert_eq!(
                (a.direction, a.port, a.size, a.data),
                (Write, 0x81, size, want)
            );
            STOP
        });
        cpu.vcpu.quiesce_pending_exit().unwrap();
        assert_eq!(cpu.vcpu.get_x86_regs().unwrap().rip, rip);
    }
}

#[test]
fn rep_ins_outs_resume_mid_batch() {
    // mov dx,e9; mov di,2000; mov cx,5; rep insb; mov si,2000; mov cx,5; rep outsb
    let mut m = Machine::new(&[
        0xba, 0xe9, 0, 0xbf, 0, 0x20, 0xb9, 5, 0, 0xf3, 0x6c, 0xbe, 0, 0x20, 0xb9, 5, 0, 0xf3, 0x6e,
    ]);
    let n = AtomicUsize::new(0);
    let handler = |e| {
        let Exit::IoPort(a) = e else { panic!("{e:?}") };
        let i = n.fetch_add(1, Relaxed);
        assert_eq!((a.port, a.size), (0xe9, 1));
        if i < 5 {
            assert_eq!(a.direction, Read);
            Done::IoRead {
                value: 0x60 + i as u32,
            }
        } else {
            assert_eq!((a.direction, a.data), (Write, 0x60 + (i - 5) as u32));
            if i == 6 || i == 9 {
                STOP
            } else {
                Done::Continue
            }
        }
    };
    run(&mut m.cpu, handler);
    assert_eq!(n.load(Relaxed), 7);
    run(&mut m.cpu, handler);
    assert_eq!(n.load(Relaxed), 10);
    assert_eq!(m.cpu.vcpu.get_x86_regs().unwrap().rcx, 0);
}

#[test]
fn mmio_all_widths_and_read_writeback() {
    // [rdi] -> accumulator -> [rdi]
    let mut m = Machine::new(&[
        0x8a, 7, 0x88, 7, 0x66, 0x8b, 7, 0x66, 0x89, 7, 0x8b, 7, 0x89, 7, 0x48, 0x8b, 7, 0x48,
        0x89, 7,
    ]);
    let v = &mut m.cpu.vcpu;
    let mut s = v.get_x86_sregs().unwrap();
    s.cr3 = 0x4000;
    s.cr4 |= 1 << 5;
    s.cr0 |= 0x80000001;
    s.efer = 0x500;
    s.cs.attributes = 0xa09b;
    s.cs.limit = u32::MAX;
    s.cs.selector = 8;
    v.set_x86_sregs(&s).unwrap();
    let mut r = v.get_x86_regs().unwrap();
    r.rdi = 0x8000;
    v.set_x86_regs(&r).unwrap();
    let value = 0x1234567889abcdef;
    for size in [1, 2, 4, 8] {
        run(&mut m.cpu, |e| {
            let Exit::Mmio(a) = e else { panic!("{e:?}") };
            assert_eq!((a.gpa, a.size), (Gpa(0x8000), size));
            if a.direction == Read {
                Done::MmioRead { value }
            } else {
                assert_eq!(a.data, value & (u64::MAX >> (64 - 8 * size)));
                STOP
            }
        });
    }
    assert_eq!(m.cpu.vcpu.get_x86_regs().unwrap().rax, value);
}

#[test]
fn shutdown_on_triple_fault() {
    let mut m = Machine::new(&[0x0f, 0x0b]);
    let mut s = m.cpu.vcpu.get_x86_sregs().unwrap();
    s.idtr.limit = 0;
    s.cr0 |= 1;
    m.cpu.vcpu.set_x86_sregs(&s).unwrap();
    run(&mut m.cpu, |e| {
        assert_eq!(e, Exit::Shutdown);
        STOP
    });
}

#[test]
fn dirty_slot_subranges_and_bad_mappings() {
    let mut m = Machine::new(&[0xc6, 6, 0, 2, 0x33, 0xc6, 6, 0, 0x20, 0x44, 0xe6, 0xe9]);
    let vm = &m.vm;
    let t = m.token;
    for gpa in [0, 0x1000, 0x7100, u64::MAX - 4095] {
        // SAFETY: Same live aligned RAM, intentionally invalid GPA ranges.
        assert!(unsafe { vm.map_region(Gpa(gpa), m.mapping) }.is_err());
    }
    let mut bits = [u64::MAX; 2];
    vm.query_dirty_bitmap(t, 0, 0x7000, &mut bits).unwrap();
    run(&mut m.cpu, |e| {
        assert!(matches!(e, Exit::IoPort(_)));
        STOP
    });
    for (offset, expected) in [(0, 1), (0, 0), (0x2000, 1), (0x2000, 0)] {
        vm.query_dirty_bitmap(t, offset, 4096, &mut bits).unwrap();
        assert_eq!(bits, [expected, 0]);
    }
    for (offset, len) in [
        (0, 0),
        (1, 4096),
        (0, 1),
        (0x6000, 8192),
        (u64::MAX - 4095, 4096),
    ] {
        assert!(vm.query_dirty_bitmap(t, offset, len, &mut bits).is_err());
        assert!(vm.prefault_region(t, offset, len).is_err());
    }
    assert!(vm.query_dirty_bitmap(t, 0, 4096, &mut []).is_err());
    vm.prefault_region(t, 0, 4096).unwrap();
    vm.unmap_region(t).unwrap();
    m.mapping.byte_len = 0;
    assert!(vm.unmap_region(t).is_err());
    let mapping = HostMapping {
        track_dirty: false,
        byte_len: 4096,
        prot: MemoryProt::RX,
        ..m.mapping
    };
    // SAFETY: RAM remains mapped until the new token is explicitly released.
    let new = unsafe { vm.map_region(Gpa(0), mapping) }.unwrap();
    assert_ne!(t, new);
    assert!(vm.query_dirty_bitmap(new, 0, 4096, &mut bits).is_err());
    vm.unmap_region(new).unwrap();
}

#[test]
fn cancel_flushes_deferred_read_before_next_instruction() {
    for mmio in [false, true] {
        let mut m = Machine::new(if mmio {
            &[0xa0, 0, 0x80, 0xe6, 0xe9]
        } else {
            &[0xe4, 0x80, 0xe6, 0xe9]
        });
        let c = m.cpu.canceller.clone();
        run(&mut m.cpu, |e| match e {
            Exit::IoPort(a) if a.direction == Read => {
                c.cancel().unwrap();
                Done::IoRead { value: 0x1234 }
            }
            Exit::Mmio(a) if a.direction == Read => {
                c.cancel().unwrap();
                Done::MmioRead { value: 0x1234 }
            }
            Exit::Canceled => STOP,
            _ => panic!("{e:?}"),
        });
        m.cpu.vcpu.quiesce_pending_exit().unwrap();
        let r = m.cpu.vcpu.get_x86_regs().unwrap();
        assert_eq!(r.rip, if mmio { 0x1003 } else { 0x1002 });
        assert_eq!(r.rax, 0x34);
        run(&mut m.cpu, |e| {
            let Exit::IoPort(a) = e else { panic!("{e:?}") };
            assert_eq!((a.port, a.data), (0xe9, 0x34));
            STOP
        });
    }
}

#[test]
fn explicit_advance_and_page_fault_delivery() {
    let mut m = Machine::new(&[0xe6, 0x80, 0xe6, 0x81]);
    m.cpu.canceller.cancel().unwrap();
    run(&mut m.cpu, |e| match e {
        Exit::Canceled => Done::AdvanceRip(2),
        Exit::IoPort(a) => {
            assert_eq!(a.port, 0x81);
            STOP
        }
        _ => panic!("{e:?}"),
    });
    m.cpu.canceller.cancel().unwrap();
    run(&mut m.cpu, |e| match e {
        Exit::Canceled => Done::InjectException {
            vector: 14,
            error_code: Some(0),
            payload: 0x8123,
        },
        Exit::IoPort(a) => {
            assert_eq!((a.port, a.data), (0xe9, 14));
            STOP
        }
        _ => panic!("{e:?}"),
    });
    assert_eq!(m.cpu.vcpu.get_x86_sregs().unwrap().cr2, 0x8123);
}
