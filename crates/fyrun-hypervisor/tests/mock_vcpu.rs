use std::sync::atomic::{AtomicUsize, Ordering};

use fyrun_hypervisor::{HypervisorVcpu, HypervisorVm, MockHypervisorVm};
use fyrun_types::{
    CpuidExit, ExitCompletion as Done, Gpa, IoAccess, IoDirection, MmioAccess, MsrEntry, MsrExit,
    VcpuExitHandler, VcpuExitReason as Exit, VcpuRunControl as Control, VmmError, X86CoreRegs,
    X86PendingEvent,
};

struct Handler<F>(F);

impl<F> VcpuExitHandler for Handler<F>
where
    F: Fn(Exit) -> Result<Done, VmmError> + Send + Sync,
{
    fn on_exit(&self, _: u32, exit: Exit) -> Result<Done, VmmError> {
        (self.0)(exit)
    }
}

fn run(cpu: &mut dyn HypervisorVcpu, steps: &[(Exit, Done)]) -> Result<Control, VmmError> {
    let calls = AtomicUsize::new(0);
    let result = cpu.run(&Handler(|exit| {
        let (expected, action) = steps[calls.fetch_add(1, Ordering::Relaxed)];
        assert_eq!(exit, expected);
        Ok(action)
    }));
    assert_eq!(calls.into_inner(), steps.len());
    result
}

fn port(direction: IoDirection, size: u8) -> Exit {
    Exit::IoPort(IoAccess {
        port: 0xe9,
        size,
        direction,
        data: 0,
        instruction_len: 2,
    })
}

fn mmio(direction: IoDirection, size: u8) -> Exit {
    Exit::Mmio(MmioAccess {
        gpa: Gpa(0x4000_0000),
        size,
        direction,
        data: 0,
        instruction_len: 3,
    })
}

fn msr(is_write: bool) -> Exit {
    Exit::Msr(MsrExit {
        index: 0x17,
        is_write,
        value: 0,
        instruction_len: 2,
    })
}

const CPUID: Exit = Exit::Cpuid(CpuidExit {
    leaf: 1,
    subleaf: 0,
    instruction_len: 2,
});
const STOP: Done = Done::Control(Control::Stop);

#[test]
fn vcpus_share_only_the_immutable_script() -> Result<(), VmmError> {
    let vm = MockHypervisorVm::with_scripted_exits(vec![Exit::Unknown(7)]);
    let mut a = vm.create_vcpu(3)?;
    let mut b = vm.create_vcpu(4)?;
    let msr = MsrEntry { index: 7, value: 9 };
    a.vcpu.set_msrs(&[msr])?;
    a.canceller.cancel()?;
    assert_eq!(b.vcpu.get_msrs(&[7])?[0].value, 0);
    run(&mut *b.vcpu, &[(Exit::Unknown(7), Done::AdvanceRip(2))])?;
    assert_eq!(b.vcpu.get_x86_regs()?.rip, 2);
    run(
        &mut *a.vcpu,
        &[
            (Exit::Canceled, Done::Control(Control::Continue)),
            (Exit::Unknown(7), STOP),
        ],
    )?;
    assert_eq!(a.vcpu.get_x86_regs()?.rip, 0);
    assert_eq!(a.vcpu.get_msrs(&[7])?, [msr]);
    Ok(())
}

#[test]
fn stopped_reads_survive_cancellation_and_retire_once() -> Result<(), VmmError> {
    for (exit, done, len) in [
        (port(IoDirection::Read, 1), Done::IoRead { value: 42 }, 2),
        (mmio(IoDirection::Read, 4), Done::MmioRead { value: 42 }, 3),
        (msr(false), Done::MsrRead { value: 42 }, 2),
        (
            CPUID,
            Done::CpuidResult {
                eax: 42,
                ebx: 1,
                ecx: 2,
                edx: 3,
            },
            2,
        ),
    ] {
        let vm = MockHypervisorVm::with_scripted_exits(vec![exit, Exit::Halt]);
        let mut handle = vm.create_vcpu(3)?;
        let cpu = handle.vcpu.as_mut();
        for ctrl in [Control::Stop, Control::Reboot, Control::Shutdown] {
            assert_eq!(run(cpu, &[(exit, Done::Control(ctrl))])?, ctrl);
            assert!(cpu.quiesce_pending_exit().is_err());
            assert_eq!(cpu.get_x86_regs()?, X86CoreRegs::default());
        }
        handle.canceller.cancel()?;
        handle.canceller.cancel()?;
        assert_eq!(run(cpu, &[(Exit::Canceled, STOP)])?, Control::Stop);
        assert!(cpu.quiesce_pending_exit().is_err());
        run(cpu, &[(exit, done), (Exit::Halt, STOP)])?;
        cpu.quiesce_pending_exit()?;
        let regs = cpu.get_x86_regs()?;
        assert_eq!((regs.rax, regs.rip), (42, len));
        if exit == CPUID {
            assert_eq!((regs.rbx, regs.rcx, regs.rdx), (1, 2, 3));
        }
        assert_eq!(run(cpu, &[])?, Control::Stop);
    }
    Ok(())
}

#[test]
fn handler_errors_and_mismatched_completions_do_not_consume_reads() -> Result<(), VmmError> {
    for (exit, wrong, correct) in [
        (
            port(IoDirection::Read, 2),
            Done::MmioRead { value: 1 },
            Done::IoRead { value: 2 },
        ),
        (
            mmio(IoDirection::Read, 4),
            Done::MsrRead { value: 1 },
            Done::MmioRead { value: 2 },
        ),
        (
            msr(false),
            Done::IoRead { value: 1 },
            Done::MsrRead { value: 2 },
        ),
    ] {
        let vm = MockHypervisorVm::with_scripted_exits(vec![exit]);
        let mut cpu = vm.create_vcpu(3)?.vcpu;
        let error = VmmError::Device("read failed".into());
        assert_eq!(cpu.run(&Handler(|_| Err(error.clone()))), Err(error));
        for invalid in [
            Done::Continue,
            Done::Control(Control::Continue),
            wrong,
            Done::AdvanceRip(2),
            Done::InjectInterrupt { vector: 32 },
        ] {
            assert!(matches!(
                run(&mut *cpu, &[(exit, invalid)]),
                Err(VmmError::HypervisorOp { .. })
            ));
            assert_eq!(cpu.get_x86_regs()?, X86CoreRegs::default());
            assert_eq!(cpu.get_pending_event()?, X86PendingEvent::None);
        }
        run(&mut *cpu, &[(exit, correct)])?;
        assert_eq!(cpu.get_x86_regs()?.rax, 2);
        cpu.quiesce_pending_exit()?;
    }
    Ok(())
}

#[test]
fn reads_respect_width_registers_and_wrapping_rip() -> Result<(), VmmError> {
    let io = Done::IoRead { value: 0xdead_beef };
    let mem = Done::MmioRead { value: u64::MAX };
    for (exit, done, rax, rdx, rip) in [
        (port(IoDirection::Read, 1), io, 0x1234_5678_0000_00ef, 0, 1),
        (port(IoDirection::Read, 2), io, 0x1234_5678_0000_beef, 0, 1),
        (port(IoDirection::Read, 4), io, 0xdead_beef, 0, 1),
        (mmio(IoDirection::Read, 3), mem, 0xff_ffff, 0, 2),
        (mmio(IoDirection::Read, 8), mem, u64::MAX, 0, 2),
        (
            msr(false),
            Done::MsrRead {
                value: 0x1122_3344_5566_7788,
            },
            0x5566_7788,
            0x1122_3344,
            1,
        ),
    ] {
        let vm = MockHypervisorVm::with_scripted_exits(vec![exit]);
        let mut cpu = vm.create_vcpu(3)?.vcpu;
        cpu.set_x86_regs(&X86CoreRegs {
            rax: 0x1234_5678_0000_0000,
            rip: u64::MAX,
            ..Default::default()
        })?;
        run(&mut *cpu, &[(exit, done)])?;
        let regs = cpu.get_x86_regs()?;
        assert_eq!((regs.rax, regs.rdx, regs.rip), (rax, rdx, rip));
    }
    Ok(())
}

#[test]
fn invalid_widths_cannot_change_registers_or_skip_the_read() -> Result<(), VmmError> {
    for (exit, result) in [
        (port(IoDirection::Read, 3), Done::IoRead { value: 1 }),
        (mmio(IoDirection::Read, 0), Done::MmioRead { value: 1 }),
        (mmio(IoDirection::Read, 9), Done::MmioRead { value: 1 }),
    ] {
        let vm = MockHypervisorVm::with_scripted_exits(vec![exit]);
        let mut cpu = vm.create_vcpu(3)?.vcpu;
        assert!(run(&mut *cpu, &[(exit, result)]).is_err());
        assert_eq!(cpu.get_x86_regs()?, X86CoreRegs::default());
        run(&mut *cpu, &[(exit, STOP)])?;
        assert!(cpu.quiesce_pending_exit().is_err());
    }
    Ok(())
}

#[test]
fn writes_retire_before_stop_and_never_accept_read_results() -> Result<(), VmmError> {
    for (exit, invalid, len) in [
        (port(IoDirection::Write, 1), Done::IoRead { value: 1 }, 2),
        (mmio(IoDirection::Write, 4), Done::MmioRead { value: 1 }, 3),
        (msr(true), Done::MsrRead { value: 1 }, 2),
    ] {
        let vm = MockHypervisorVm::with_scripted_exits(vec![exit, Exit::Halt]);
        let mut cpu = vm.create_vcpu(3)?.vcpu;
        assert!(run(&mut *cpu, &[(exit, invalid)]).is_err());
        assert_eq!(cpu.get_x86_regs()?, X86CoreRegs::default());
        run(&mut *cpu, &[(exit, STOP)])?;
        cpu.quiesce_pending_exit()?;
        assert_eq!(cpu.get_x86_regs()?.rip, len);
        run(&mut *cpu, &[(Exit::Halt, STOP)])?;
        assert_eq!(cpu.get_x86_regs()?.rip, len);
    }
    Ok(())
}

#[test]
fn cpuid_policy_and_msr_fault_preserve_machine_dispatch_semantics() -> Result<(), VmmError> {
    let vm = MockHypervisorVm::with_scripted_exits(vec![CPUID, msr(false), Exit::InterruptWindow]);
    let mut cpu = vm.create_vcpu(3)?.vcpu;
    let fault = Done::InjectException {
        vector: 13,
        error_code: Some(0),
        payload: 0,
    };
    run(
        &mut *cpu,
        &[
            (CPUID, Done::Continue),
            (msr(false), fault),
            (Exit::InterruptWindow, STOP),
        ],
    )?;
    assert_eq!(cpu.get_x86_regs()?.rip, 2);
    assert_eq!(
        cpu.get_pending_event()?,
        X86PendingEvent::Exception {
            vector: 13,
            error_code: Some(0),
            payload: 0
        }
    );
    cpu.quiesce_pending_exit()
}

#[test]
fn cross_thread_cancel_preempts_the_next_scripted_exit() -> Result<(), VmmError> {
    let vm = MockHypervisorVm::with_scripted_exits(vec![Exit::InterruptWindow, Exit::Halt]);
    let mut handle = vm.create_vcpu(3)?;
    let cancel = handle.canceller;
    assert_eq!(cancel.vcpu_id(), handle.vcpu.vcpu_id());
    let result = handle.vcpu.run(&Handler(|exit| match exit {
        Exit::InterruptWindow => {
            std::thread::scope(|scope| scope.spawn(|| cancel.cancel()).join().unwrap())?;
            Ok(Done::InjectInterrupt { vector: 32 })
        }
        Exit::Canceled => Ok(Done::Control(Control::Reboot)),
        other => panic!("unexpected exit {other:?}"),
    }))?;
    assert_eq!(result, Control::Reboot);
    assert_eq!(
        handle.vcpu.get_pending_event()?,
        X86PendingEvent::Interrupt { vector: 32 }
    );
    run(&mut *handle.vcpu, &[(Exit::Halt, STOP)])?;
    Ok(())
}
