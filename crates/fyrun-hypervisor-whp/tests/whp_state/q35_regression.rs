#![cfg(all(windows, target_arch = "x86_64"))]
use crate::common::*;
use fyrun_types::{
    ExitCompletion as C, MemoryProt, VcpuExitReason as E, VcpuRunControl, VmmError,
    X86PendingEvent as Pending, X86VcpuRunState as State,
};
use std::sync::Mutex;

fn available() -> bool {
    match fyrun_hypervisor_whp::caps::probe_host_caps() {
        Ok(caps) => caps.local_apic_emulation && caps.dirty_page_tracking,
        Err(VmmError::HypervisorUnavailable(_)) => false,
        Err(e) => panic!("WHP capability query: {e}"),
    }
}

#[test]
fn relocated_bar_rearms_dirty_tracking_and_old_gpa_exits() {
    if !available() {
        return;
    }
    let backing = HostRam::new(0x3000);
    let guest = Guest::new(config(1));
    let mut cpu = guest.vcpu(0);
    let mapping = backing.mapping(MemoryProt::RWX, true);
    let dirty = |token| {
        let mut bits = [u64::MAX];
        guest
            .vm
            .query_dirty_bitmap(token, 0, 0x3000, &mut bits)
            .unwrap();
        bits[0]
    };
    guest.program(&[0x89, 0x03]); // mov [rbx],eax
    let mut r = start_regs(0);
    let mut stale = None;
    for base in [0xc000_0000, 0xc100_0000, 0xc000_0000] {
        let token = map(&*guest.vm, base, mapping);
        if let Some(old) = stale {
            assert_ne!(old, token);
            assert!(guest.vm.unmap_region(old).is_err());
            assert!(guest.vm.query_dirty_bitmap(old, 0, 4096, &mut [0]).is_err());
        }
        dirty(token);
        assert_eq!(dirty(token), 0);
        r.rbx = base + 0x1008;
        for value in [0x1234, 0x5678] {
            r.rax = value;
            cpu.vcpu.set_x86_regs(&r).unwrap();
            run_ok(&mut cpu, unexpected);
            assert_eq!(backing.read_u32(0x1008), value as u32);
            assert_eq!(dirty(token), 2);
            assert_eq!(dirty(token), 0);
        }
        guest.vm.unmap_region(token).unwrap();
        stale = Some(token);
        r.rax = 0;
        cpu.vcpu.set_x86_regs(&r).unwrap();
        let trapped = Mutex::new(0);
        run_ok(&mut cpu, |e| match e {
            E::Mmio(a) if a.gpa.0 == r.rbx => {
                *trapped.lock().unwrap() += 1;
                Ok(C::Continue)
            }
            other => unexpected(other),
        });
        assert_eq!(*trapped.lock().unwrap(), 1);
        assert_eq!(backing.read_u32(0x1008), 0x5678);
    }
}

#[test]
fn sti_shadow_ends_at_retirement_of_intercepted_cpuid() {
    if !available() {
        return;
    }
    let guest = Guest::new(config(1));
    let mut cpu = guest.vcpu(0);
    // mov eax,1; sti; cpuid; in al,0xe0. Stop before each intercepted instruction.
    guest.program(&[0xb8, 1, 0, 0, 0, 0xfb, 0x0f, 0xa2, 0xe4, 0xe0]);
    let stop = C::Control(VcpuRunControl::Stop);
    run_ok(&mut cpu, |e| match e {
        E::Cpuid(_) => Ok(stop),
        other => unexpected(other),
    });
    let irq = Pending::Interrupt { vector: 0x41 };
    assert_eq!(cpu.vcpu.get_x86_regs().unwrap().rip, CODE + 6);
    assert!(cpu.vcpu.set_pending_event(irq).is_err());
    assert_eq!(cpu.vcpu.get_pending_event(), Ok(Pending::None));
    run_ok(&mut cpu, |e| match e {
        E::Cpuid(_) => Ok(C::Continue),
        E::IoPort(io) if io.port == 0xe0 => Ok(stop),
        other => unexpected(other),
    });
    assert_eq!(cpu.vcpu.get_x86_regs().unwrap().rip, CODE + 8);
    cpu.vcpu.set_pending_event(irq).unwrap();
    assert_eq!(cpu.vcpu.get_pending_event(), Ok(irq));
    let events = Mutex::new(Vec::new());
    run_ok(&mut cpu, |e| match e {
        E::IoPort(io) if io.port == PORT_VECTOR => {
            events.lock().unwrap().push(io.data);
            Ok(C::Continue)
        }
        E::IoPort(io) if io.port == 0xe0 => {
            assert_eq!(*events.lock().unwrap(), [0x41]);
            Ok(C::IoRead { value: 0 })
        }
        E::IoapicEoi { vector: 0x41 } => Ok(C::Continue),
        other => unexpected(other),
    });
    assert_eq!(cpu.vcpu.get_pending_event(), Ok(Pending::None));
}

#[test]
fn pending_nmi_wakes_cli_halt_once_before_next_instruction() {
    if !available() {
        return;
    }
    let guest = Guest::new(config(1));
    let mut cpu = guest.vcpu(0);
    guest.program(&[0xe6, 0xe0]); // sentinel after the restored HLT
    cpu.vcpu.set_run_state(State::Halted).unwrap();
    let irq = Pending::Interrupt { vector: 0x41 };
    assert!(cpu.vcpu.set_pending_event(irq).is_err());
    assert_eq!(cpu.vcpu.get_run_state(), Ok(State::Halted));
    for _ in 0..2 {
        cpu.vcpu.set_pending_event(Pending::Nmi).unwrap();
    }
    assert_eq!(cpu.vcpu.get_run_state(), Ok(State::Runnable));
    assert!(cpu.vcpu.set_pending_event(irq).is_err());
    assert_eq!(cpu.vcpu.get_pending_event(), Ok(Pending::Nmi));
    let events = Mutex::new(Vec::new());
    run_ok(&mut cpu, |e| match e {
        E::IoPort(io) if matches!(io.port, PORT_VECTOR | 0xe0) => {
            events.lock().unwrap().push((io.port, io.data));
            Ok(C::Continue)
        }
        other => unexpected(other),
    });
    assert_eq!(
        events.into_inner().unwrap(),
        [(PORT_VECTOR, 2), (0xe0, 255)]
    );
    assert_eq!(cpu.vcpu.get_pending_event(), Ok(Pending::None));
}
