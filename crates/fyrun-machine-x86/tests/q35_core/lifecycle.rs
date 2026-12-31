use crate::common::{kernel, recorder::Recorder, section, *};
use fyrun_hypervisor::MockHypervisorVm;
use fyrun_machine_x86::{Boot, Machine};
use fyrun_types::*;
use std::{
    io::Cursor,
    sync::{Arc, atomic::Ordering::SeqCst},
};

fn scripted(n: u16, exits: Vec<VcpuExitReason>) -> Machine {
    Machine::new(
        topology(n),
        Arc::new(MockHypervisorVm::with_scripted_exits(exits)),
        Boot::Manual,
    )
    .unwrap()
}
fn bytes<const N: usize>(m: &Machine, g: u64) -> [u8; N] {
    let mut d = [0; N];
    m.memory().read_gpa(Gpa(g), &mut d).unwrap();
    d
}
#[test]
fn linux_entry_e820_initrd_and_ap() {
    let image = kernel::image(&[0xfa, 0xf4]);
    let mut m = Machine::new(
        topology(2),
        Arc::new(MockHypervisorVm::default()),
        Boot::Linux {
            bzimage: &image,
            initrd: b"initrd",
            cmdline: "console=ttyS0",
        },
    )
    .unwrap();
    let g = m.with_cpu(0, |c| c.get_x86_regs()).unwrap();
    assert_eq!(g.rip, 0x200200);
    assert_eq!(bytes::<2>(&m, g.rip), [0xfa, 0xf4]);
    assert_eq!(bytes::<1>(&m, g.rsi + 0x1e8), [4]);
    assert_eq!(u64::from_le_bytes(bytes(&m, g.rsi + 0x2d0 + 40)), 0x100000);
    let ptr = |o| u64::from(u32::from_le_bytes(bytes(&m, g.rsi + o)));
    assert_eq!(bytes::<6>(&m, ptr(0x218)), *b"initrd");
    assert_eq!(bytes::<14>(&m, ptr(0x228)), *b"console=ttyS0\0");
    let s = m.with_cpu(0, |c| c.get_x86_sregs()).unwrap();
    assert_eq!(s.cs.selector, 16);
    assert_eq!(s.ds.selector, 24);
    assert_eq!(s.efer, 0x500);
    assert_eq!(u64::from_le_bytes(bytes(&m, s.cr3)), s.cr3 + 4099);
    assert_eq!(
        m.with_cpu(1, |c| c.get_run_state()).unwrap(),
        X86VcpuRunState::WaitForSipi
    );
    assert!(
        Machine::new(
            topology(1),
            Arc::new(MockHypervisorVm::default()),
            Boot::Linux {
                bzimage: &image[..200],
                initrd: &[],
                cmdline: ""
            }
        )
        .is_err()
    );
}

#[test]
fn reset_vector_flash_permissions_and_ap() {
    let mut m = Machine::new(
        topology(2),
        Arc::new(MockHypervisorVm::default()),
        Boot::Ovmf {
            code: &[0xfa; 4096],
            vars: &[0x31; 4096],
        },
    )
    .unwrap();
    let cs = m.with_cpu(0, |c| Ok(c.get_x86_sregs()?.cs)).unwrap();
    assert_eq!(
        (cs.selector, cs.base, cs.limit),
        (0xf000, 0xffff0000, 65535)
    );
    let ip = m.with_cpu(0, |c| Ok(c.get_x86_regs()?.rip)).unwrap();
    assert_eq!(cs.base + ip, 0xfffffff0);
    assert_eq!(bytes::<1>(&m, cs.base + ip), [0xfa]);
    assert!(m.memory().write_gpa(Gpa(cs.base + ip), &[0]).is_err());
    assert_eq!(bytes::<1>(&m, 0xffffe000), [0x31]);
    m.memory().write_gpa(Gpa(0xffffe000), &[0]).unwrap();
    assert_eq!(
        m.with_cpu(1, |c| c.get_run_state()).unwrap(),
        X86VcpuRunState::WaitForSipi
    );
}

#[test]
fn stopped_roundtrip_and_corrupt_load() {
    let mut m = scripted(2, vec![]);
    let src = m.interrupts().source(32).unwrap();
    src.set_gsi_level(19, true).unwrap();
    write(&m, 0xfec00000, 0x36);
    write(&m, 0xfec00010, 0x8041);
    m.with_cpu(1, |c| {
        c.set_x86_regs(&X86CoreRegs {
            rax: 76,
            ..Default::default()
        })?;
        c.set_xsave(&[2, 4])?;
        c.set_lapic_state(&[123])?;
        c.set_msrs(&[MsrEntry {
            index: 0x174,
            value: 5,
        }])?;
        c.set_pending_event(X86PendingEvent::Nmi)
    })
    .unwrap();
    write(&m, 0xe0000004, 6);
    m.memory().write_gpa(Gpa(1234), &[42]).unwrap();
    let mut data = Cursor::new(Vec::new());
    let info = m.save(&mut data).unwrap();
    m.with_cpu(1, |c| {
        c.set_x86_regs(&X86CoreRegs::default())?;
        c.set_xsave(&[])?;
        c.set_lapic_state(&[])?;
        c.set_msrs(&[MsrEntry {
            index: 0x174,
            value: 7,
        }])?;
        c.set_pending_event(X86PendingEvent::None)
    })
    .unwrap();
    src.set_gsi_level(19, false).unwrap();
    m.interrupts().eoi(0x41).unwrap();
    write(&m, 0xe0000004, 0);
    m.memory().write_gpa(Gpa(1234), &[0]).unwrap();
    data.set_position(0);
    m.restore(&mut data).unwrap();
    assert_eq!(read(&m, 0xe0000004), 6);
    assert_eq!(read(&m, 0xfec00010), 0xc041);
    assert_eq!(bytes::<1>(&m, 1234), [42]);
    m.with_cpu(1, |c| {
        assert_eq!(c.get_x86_regs()?.rax, 76);
        assert_eq!(c.get_xsave()?, [2, 4]);
        assert_eq!(c.get_lapic_state()?, [123]);
        assert_eq!(c.get_msrs(&[0x174])?[0].value, 5);
        assert_eq!(c.get_pending_event()?, X86PendingEvent::Nmi);
        Ok(())
    })
    .unwrap();
    let mut truncated = Cursor::new(&data.get_ref()[..data.get_ref().len() - 1]);
    assert!(m.restore(&mut truncated).is_err());
    assert!(m.is_stopped());
    assert!(m.resume().is_err());
    let mut other = scripted(2, vec![]);
    let (_, start) = section::q35(data.get_ref(), &info);
    data.get_mut()[start] ^= 1;
    data.set_position(0);
    let err = other.restore(&mut data).unwrap_err();
    assert!(err.to_string().contains("mid-load"), "{err}");
    assert!(other.resume().is_err());
}

#[test]
fn nvme_fault_continues_to_shutdown_after_restore() {
    let disk = Disk::new(false);
    let mut m = scripted(
        1,
        vec![
            VcpuExitReason::Mmio(MmioAccess {
                gpa: Gpa(BAR + 1),
                size: 1,
                direction: IoDirection::Write,
                data: 3,
                instruction_len: 3,
            }),
            VcpuExitReason::Shutdown,
        ],
    );
    disk.attach(&mut m, DiskFormat::RawSparse);
    let mut stream = Cursor::new(Vec::new());
    let sections = m.save(&mut stream).unwrap();
    assert!(sections.iter().any(|s| s.device_kind == "nvme"));
    stream.set_position(0);
    m.restore(&mut stream).unwrap();
    m.resume().unwrap();
    assert_eq!(m.join().unwrap(), VcpuRunControl::Shutdown);
    assert_eq!(m.with_cpu(0, |c| Ok(c.get_x86_regs()?.rip)).unwrap(), 3);
}

struct Unwind;
impl IoPortHandler for Unwind {
    fn io_read(&self, _: u16, _: &mut [u8]) -> BusAccessResult {
        panic!("injected exit panic")
    }
    fn io_write(&self, _: u16, _: &[u8]) -> BusAccessResult {
        BusAccessResult::Fault
    }
}
#[test]
fn smp_pause_resume_and_peer_unwind() {
    let mut m = scripted(4, vec![VcpuExitReason::Canceled; 256]);
    for _ in 0..4 {
        m.resume().unwrap();
        assert_eq!(m.pause().unwrap(), VcpuRunControl::Stop)
    }
    for exit in [
        VcpuExitReason::Unknown(77),
        VcpuExitReason::IoPort(IoAccess {
            port: 0x99,
            size: 1,
            direction: IoDirection::Read,
            data: 0,
            instruction_len: 2,
        }),
    ] {
        let mut broken = scripted(3, vec![exit]);
        broken.bus().register_io(0x99, 1, Arc::new(Unwind)).unwrap();
        broken.resume().unwrap();
        assert!(broken.join().is_err());
        assert!(broken.resume().is_err());
        assert!(broken.close().is_err());
    }
}

#[test]
fn cpuid_msr_cancel_and_halt_completion() {
    let mut m = scripted(
        1,
        vec![
            VcpuExitReason::Canceled,
            VcpuExitReason::Cpuid(CpuidExit {
                leaf: 1,
                subleaf: 0,
                instruction_len: 2,
            }),
            VcpuExitReason::Msr(MsrExit {
                index: 0x176,
                is_write: true,
                value: 0x1000,
                instruction_len: 2,
            }),
            VcpuExitReason::Msr(MsrExit {
                index: u32::MAX,
                is_write: false,
                value: 0,
                instruction_len: 2,
            }),
            VcpuExitReason::Halt,
        ],
    );
    m.resume().unwrap();
    assert_eq!(m.join().unwrap(), VcpuRunControl::Stop);
    m.with_cpu(0, |cpu| {
        assert_eq!(cpu.get_x86_regs()?.rip, 4);
        assert_eq!(
            cpu.get_pending_event()?,
            X86PendingEvent::Exception {
                vector: 13,
                error_code: Some(0),
                payload: 0
            }
        );
        Ok(())
    })
    .unwrap()
}

#[test]
fn retry_unmap_or_hold_backing_on_error_and_unwind() {
    for (refusals, panic) in [(1, false), (2, false), (0, true)] {
        let hv = Arc::new(Recorder::default());
        hv.refusals.store(refusals, SeqCst);
        hv.panic_unmap.store(panic, SeqCst);
        let m = Machine::new(topology(1), hv.clone(), Boot::Manual).unwrap();
        m.memory().write_gpa(Gpa(0), &[0x77]).unwrap();
        let failed = refusals == 2 || panic;
        assert_eq!(m.close().is_err(), failed);
        assert_eq!(hv.unmaps.load(SeqCst), 2);
        let maps = hv.maps.lock().unwrap();
        assert_eq!(maps.len(), usize::from(failed));
        if failed {
            let mut b = [0];
            // SAFETY: Recorder still has an active mapping, so the HV lifetime
            // contract requires its full backing to remain readable.
            unsafe { guest_mem_ops::guest_read_bytes(maps[0].1.host_ptr as *const u8, &mut b) }
            assert_eq!(b, [0x77]);
        }
    }
}

#[test]
fn intercepted_misc_enable_default_write_and_restore() {
    use VcpuExitReason::{Halt, Msr};
    let access = |is_write, value| {
        Msr(MsrExit {
            index: 0x1a0,
            is_write,
            value,
            instruction_len: 2,
        })
    };
    let read = access(false, 0);
    let value = 0x4_0040_0001;
    let mut m = scripted(
        1,
        vec![
            read,
            Halt,
            access(true, value),
            read,
            Halt,
            access(true, 0),
            read,
            Halt,
            read,
            Halt,
        ],
    );
    let step = |m: &mut Machine| {
        m.resume().unwrap();
        assert_eq!(m.join().unwrap(), VcpuRunControl::Stop);
        m.with_cpu(0, |cpu| {
            assert_eq!(cpu.get_pending_event()?, X86PendingEvent::None);
            let g = cpu.get_x86_regs()?;
            Ok(g.rax | (g.rdx << 32))
        })
        .unwrap()
    };
    assert_eq!(step(&mut m), 1);
    assert_eq!(step(&mut m), value);
    let mut stream = Cursor::new(Vec::new());
    let sections = m.save(&mut stream).unwrap();
    section::q35(stream.get_ref(), &sections);
    assert_eq!(step(&mut m), 0);
    stream.set_position(0);
    m.restore(&mut stream).unwrap();
    // Clear the saved RDMSR result to require a fresh read of the shadow.
    m.with_cpu(0, |cpu| cpu.set_x86_regs(&X86CoreRegs::default()))
        .unwrap();
    assert_eq!(step(&mut m), value);
}

#[test]
fn last_variable_mtrr_fixed_ranges_and_optional_msrs_roundtrip() {
    let mut m = scripted(1, vec![]);
    let indices = [
        0x21e, 0x21f, 0x250, 0x258, 0x259, 0x268, 0x269, 0x26a, 0x26b, 0x26c, 0x26d, 0x26e, 0x26f,
        0x2ff, 0x6e0, 0x3b, 0xda0, 0x48,
    ];
    let saved = indices.map(|index| MsrEntry {
        index,
        value: 0x1_0000_0000 + u64::from(index),
    });
    m.with_cpu(0, |cpu| {
        cpu.set_msrs(&[MsrEntry {
            index: 0xfe,
            value: 0x510,
        }])?;
        cpu.set_msrs(&saved)
    })
    .unwrap();
    let mut stream = Cursor::new(Vec::new());
    m.save(&mut stream).unwrap();
    m.with_cpu(0, |cpu| {
        cpu.set_msrs(&indices.map(|index| MsrEntry { index, value: 0 }))
    })
    .unwrap();
    stream.set_position(0);
    m.restore(&mut stream).unwrap();
    assert_eq!(m.with_cpu(0, |cpu| cpu.get_msrs(&indices)).unwrap(), saved);
    // A narrower target must not silently drop the last variable pair.
    m.with_cpu(0, |cpu| {
        cpu.set_msrs(&[MsrEntry {
            index: 0xfe,
            value: 0x50f,
        }])
    })
    .unwrap();
    stream.set_position(0);
    assert!(matches!(m.restore(&mut stream), Err(VmmError::VmState(_))));
    assert!(m.resume().is_err());
}

#[test]
fn initrd_must_clear_the_full_decompressor_workspace() {
    // 4 MiB RAM. The tiny compressed payload starts at 2 MiB and
    // init_size reserves through 3 MiB. One extra byte costs a full page.
    let image = kernel::image(&[0xf4]);
    let initrd = vec![0; 0x100001];
    let boot = |len| {
        Machine::new(
            topology(1),
            Arc::new(MockHypervisorVm::default()),
            Boot::Linux {
                bzimage: &image,
                initrd: &initrd[..len],
                cmdline: "",
            },
        )
    };
    let m = boot(0x100000).unwrap();
    assert_eq!(u32::from_le_bytes(bytes(&m, 0x7000 + 0x218)), 0x300000);
    m.close().unwrap();
    assert!(
        matches!(boot(0x100001),Err(VmmError::InvalidConfig(e)) if e.contains("initrd overlaps"))
    );
}
