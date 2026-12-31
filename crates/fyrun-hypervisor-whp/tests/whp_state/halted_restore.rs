//! Live WHP activity after replaying a LAPIC image.
#![cfg(all(windows, target_arch = "x86_64"))]

use crate::common::*;
use fyrun_hypervisor::VcpuHandle;
use fyrun_types::{
    ExitCompletion, MsiMessage, VcpuExitReason, VcpuRunControl, X86VcpuRunState::Halted,
};
use std::{sync::Arc, thread, time::Duration};

fn cancel_only(cpu: &mut VcpuHandle, sticky: bool) {
    let (done, wait) = std::sync::mpsc::channel::<()>();
    let cancel = Arc::clone(&cpu.canceller);
    thread::scope(|scope| {
        let watchdog = scope.spawn(move || {
            let limit = if sticky {
                Duration::from_secs(3)
            } else {
                Duration::from_millis(40)
            };
            let expired =
                wait.recv_timeout(limit) == Err(std::sync::mpsc::RecvTimeoutError::Timeout);
            if expired {
                cancel.cancel().unwrap();
            }
            expired
        });
        assert_eq!(
            cpu.vcpu.run(&OnExit(|_, exit| match exit {
                VcpuExitReason::Canceled => Ok(ExitCompletion::Control(VcpuRunControl::Stop)),
                other => unexpected(other),
            })),
            Ok(VcpuRunControl::Stop)
        );
        drop(done);
        assert_eq!(watchdog.join().unwrap(), !sticky, "wrong cancel source");
    });
}

#[test]
fn halted_bsp_and_ap_survive_lapic_restore_and_cancel() {
    for id in [0, 1] {
        for interrupts in [false, true] {
            let guest = Guest::new(config(2));
            // Post-HLT RIP is the OUT sentinel. Every interrupt handler reports its vector.
            let rip = guest.program(&[if interrupts { 0xfb } else { 0xfa }, 0xf4]);
            let mut cpu = guest.vm.create_vcpu(id).unwrap();
            let s = long_mode(&cpu.vcpu.get_x86_sregs().unwrap());
            let mut g = start_regs(id);
            g.rip = rip;
            if interrupts {
                g.rflags |= 1 << 9;
            }
            let msrs = cpu
                .vcpu
                .get_msrs(&[0x10, 0x174, 0x175, 0x176, 0x277, 0x2ff])
                .unwrap();
            let xsave = cpu.vcpu.get_xsave().unwrap();
            let mut lapic = cpu.vcpu.get_lapic_state().unwrap();
            lapic[0xf0..0xf4].copy_from_slice(&0x1ffu32.to_le_bytes());
            if !interrupts {
                // Vector 0x41 is pending but masked by CLI. Keep it queued through restore.
                lapic[0x220] = 2;
            }
            // Second pass starts halted. A stale 2 after State2 must also survive real entry.
            for (repeat, reverse) in [(false, false), (true, false), (true, true)] {
                let c = &mut cpu.vcpu;
                c.set_x86_sregs(&s).unwrap();
                c.set_x86_regs(&g).unwrap();
                c.set_msrs(&msrs).unwrap();
                c.set_xsave(&xsave).unwrap();
                if repeat {
                    c.request_interrupt_window(true).unwrap();
                    cpu.canceller.cancel().unwrap();
                }
                if reverse {
                    c.set_run_state(Halted).unwrap();
                    c.set_lapic_state(&lapic).unwrap();
                } else {
                    c.set_lapic_state(&lapic).unwrap();
                    c.set_run_state(Halted).unwrap();
                }
                if repeat {
                    c.request_interrupt_window(false).unwrap();
                }
                assert_eq!(c.get_run_state(), Ok(Halted));
                assert_eq!(c.get_x86_regs(), Ok(g));
                if repeat {
                    // The restore must not consume a caller's sticky cancel.
                    cancel_only(&mut cpu, true);
                }
                cancel_only(&mut cpu, false);
                assert_eq!(cpu.vcpu.get_run_state(), Ok(Halted));
                assert_eq!(cpu.vcpu.get_x86_regs(), Ok(g));
                assert_eq!(cpu.vcpu.get_lapic_state().unwrap()[0x220], lapic[0x220]);
            }
            // A fixed MSI wakes STI/HLT. An NMI wakes CLI/HLT.
            let expected = if interrupts { 0x41 } else { 2 };
            guest
                .vm
                .signal_msi(MsiMessage {
                    address: 0xfee0_0000 | (u64::from(id) << 12),
                    data: if interrupts { expected } else { 4 << 8 },
                })
                .unwrap();
            let seen = std::sync::Mutex::new(Vec::new());
            run_ok(&mut cpu, |exit| match exit {
                VcpuExitReason::IoPort(io) if io.port == PORT_VECTOR => {
                    seen.lock().unwrap().push(io.data);
                    Ok(ExitCompletion::Continue)
                }
                VcpuExitReason::IoapicEoi { vector: 0x41 } => Ok(ExitCompletion::Continue),
                other => unexpected(other),
            });
            assert_eq!(seen.into_inner().unwrap(), [expected]);
        }
    }
}
