//! Live WHP tests of CPUID, MSR, `#GP` interception, exception injection, and triple faults.
#![cfg(all(windows, target_arch = "x86_64"))]

use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::common::*;
use vmm_contracts::{
    CpuidEntry, ExitCompletion, VcpuExitReason, VcpuRunControl, VmmError, X86VcpuRunState,
};

const STOP: ExitCompletion = ExitCompletion::Control(VcpuRunControl::Stop);
const READ_VALUE: u64 = 0x1122_3344_5566_7788;

#[test]
fn cpuid_policy_defaults_and_handler_override() {
    let mut cfg = config(2);
    let entry = |leaf, value| CpuidEntry {
        leaf,
        subleaf: 0,
        eax: value,
        ebx: value,
        ecx: value,
        edx: value,
    };
    cfg.cpuid_policy = vec![entry(0x1, u32::MAX), entry(0x4000_0010, 0x1234)];
    let guest = Guest::new(cfg);
    let mut cpu = guest.vcpu(1);
    cpu.vcpu
        .set_run_state(X86VcpuRunState::Runnable)
        .expect("start vCPU 1");
    let end = guest.program(&[0x0F, 0xA2]);
    let mut query = |leaf: u64, answer: ExitCompletion| {
        let mut regs = start_regs(1);
        regs.rax = 0xAAAA_AAAA_0000_0000 | leaf;
        cpu.vcpu.set_x86_regs(&regs).expect("regs");
        run_ok(&mut cpu, |exit| match exit {
            VcpuExitReason::Cpuid(c) => {
                assert_eq!((u64::from(c.leaf), c.instruction_len), (leaf, 2));
                Ok(answer)
            }
            other => unexpected(other),
        });
        let r = cpu.vcpu.get_x86_regs().expect("regs");
        assert_eq!(r.rip, end + DONE.len() as u64);
        [r.rax, r.rbx, r.rcx, r.rdx]
    };

    assert_eq!(
        query(0x4000_0010, ExitCompletion::Continue),
        [0x1234; 4],
        "policy leaf"
    );
    let leaf1 = query(1, ExitCompletion::Continue);
    assert_eq!(leaf1[1] >> 24, 1, "initial APIC ID follows the vCPU");
    assert_eq!(leaf1[2] & (1 << 21), 0, "no x2APIC in an xAPIC partition");
    let deadline = guest.vm.caps().tsc_deadline_supported;
    assert_eq!(leaf1[2] & (1 << 24) != 0, deadline, "TSC-deadline (P008)");
    let all_ones = ExitCompletion::CpuidResult {
        eax: 1,
        ebx: 2,
        ecx: u32::MAX,
        edx: 4,
    };
    let forced = query(1, all_ones);
    assert_eq!((forced[0], forced[1], forced[3]), (1, 2, 4));
    assert_eq!(forced[2] & (1 << 24) != 0, deadline, "P008 beats handler");
    let features = query(7, ExitCompletion::Continue);
    assert_ne!(features[1], 0, "unlisted leaf keeps the hypervisor result");

    guest.program(&[0x0F, 0xA2]);
    let mut regs = start_regs(1);
    regs.rax = 1;
    cpu.vcpu.set_x86_regs(&regs).expect("regs");
    assert_eq!(run(&mut cpu, |_| Ok(STOP)), Ok(VcpuRunControl::Stop));
    let regs = cpu.vcpu.get_x86_regs().expect("regs");
    assert_eq!((regs.rip, regs.rax), (CODE, 1), "Control leaves CPUID");
}

/// Exception stubs report `(error code, vector)` over ports; this collects them.
fn collect_vectors(
    log: &Mutex<Vec<(u16, u32)>>,
    exit: VcpuExitReason,
) -> Result<ExitCompletion, VmmError> {
    match exit {
        VcpuExitReason::IoPort(io) if matches!(io.port, PORT_VECTOR | PORT_ERROR) => {
            log.lock().expect("log").push((io.port, io.data));
            Ok(ExitCompletion::Continue)
        }
        other => unexpected(other),
    }
}

#[test]
fn msr_exits_and_injected_exceptions_reach_the_guest() {
    let guest = Guest::new(config(1));
    let mut cpu = guest.vcpu(0);
    let msr = 0xDEAD_BEEF;

    guest.program(&[0x0F, 0x32]);
    let mut regs = start_regs(0);
    (regs.rcx, regs.rdx) = (msr, u64::MAX);
    cpu.vcpu.set_x86_regs(&regs).expect("regs");
    run_ok(&mut cpu, |exit| match exit {
        VcpuExitReason::Msr(m) => {
            assert_eq!(
                (u64::from(m.index), m.is_write, m.instruction_len),
                (msr, false, 2)
            );
            Ok(ExitCompletion::MsrRead { value: READ_VALUE })
        }
        other => unexpected(other),
    });
    let r = cpu.vcpu.get_x86_regs().expect("regs");
    assert_eq!((r.rax, r.rdx), (READ_VALUE & 0xFFFF_FFFF, READ_VALUE >> 32));

    guest.program(&[0x0F, 0x30]);
    (regs.rax, regs.rdx) = (0x5566_7788, 0x1122_3344);
    cpu.vcpu.set_x86_regs(&regs).expect("regs");
    run_ok(&mut cpu, |exit| match exit {
        VcpuExitReason::Msr(m) => {
            assert_eq!((m.is_write, m.value), (true, READ_VALUE));
            Ok(ExitCompletion::Continue)
        }
        other => unexpected(other),
    });

    // P003: the handler refuses the MSR, so the guest takes #GP(0) on the RDMSR itself.
    guest.program(&[0x0F, 0x32]);
    guest.set_stub(13, &gp_skip_stub());
    cpu.vcpu.set_x86_regs(&regs).expect("regs");
    let log = Mutex::new(Vec::new());
    run_ok(&mut cpu, |exit| match exit {
        VcpuExitReason::Msr(_) => Ok(ExitCompletion::InjectException {
            vector: 13,
            error_code: Some(0),
            payload: 0,
        }),
        other => collect_vectors(&log, other),
    });
    assert_eq!(
        *log.lock().expect("log"),
        [(PORT_ERROR, CODE as u32), (PORT_VECTOR, 13)],
        "saved RIP is the faulting instruction"
    );

    // An MMIO read answered with #PF delivers the error code and loads CR2.
    guest.program(&[0x8B, 0x03]);
    cpu.vcpu.set_x86_regs(&start_regs(0)).expect("regs");
    let faulted = AtomicU32::new(0);
    let log = Mutex::new(Vec::new());
    run_ok(&mut cpu, |exit| match exit {
        VcpuExitReason::Mmio(_) if faulted.fetch_add(1, Ordering::Relaxed) == 0 => {
            Ok(ExitCompletion::InjectException {
                vector: 14,
                error_code: Some(0x2),
                payload: 0xDEAD_0000,
            })
        }
        VcpuExitReason::Mmio(_) => Ok(ExitCompletion::MmioRead { value: 7 }),
        other => collect_vectors(&log, other),
    });
    assert_eq!(
        *log.lock().expect("log"),
        [(PORT_ERROR, 2), (PORT_VECTOR, 14)]
    );
    assert_eq!(cpu.vcpu.get_x86_sregs().expect("sregs").cr2, 0xDEAD_0000);
    assert_eq!(cpu.vcpu.get_x86_regs().expect("regs").rax, 7, "retried");
}

/// `#GP` stub reporting the saved RIP on `PORT_ERROR`, then resuming after a 2-byte instruction:
/// pop rax; mov eax, [rsp]; out; mov al, 13; out; add qword [rsp], 2; iretq.
fn gp_skip_stub() -> Vec<u8> {
    let mut code = vec![0x58, 0x8B, 0x04, 0x24, 0xE7, PORT_ERROR as u8];
    code.extend([0xB0, 13, 0xE6, PORT_VECTOR as u8]);
    code.extend([0x48, 0x83, 0x04, 0x24, 0x02, 0x48, 0xCF]);
    code
}

#[test]
fn intercepted_msr_gp_becomes_an_msr_exit_and_other_gps_are_reflected() {
    let mut cfg = config(1);
    cfg.intercept_msr_gp = true;
    let guest = Guest::new(cfg);
    let mut cpu = guest.vcpu(0);
    guest.set_stub(13, &gp_skip_stub());

    // The host raises #GP for a non-canonical SYSENTER_EIP. An accepting handler commits the
    // full pointer logically even where the backing register only accepts 32 bits.
    guest.program(&[0x0F, 0x30]);
    let mut regs = start_regs(0);
    (regs.rcx, regs.rdx, regs.rax) = (0x176, 0x1234_0000, 0x8765_4321);
    cpu.vcpu.set_x86_regs(&regs).expect("regs");
    let exits = AtomicU32::new(0);
    run_ok(&mut cpu, |exit| match exit {
        VcpuExitReason::Msr(m) => {
            assert_eq!(
                (m.index, m.is_write, m.value),
                (0x176, true, 0x1234_0000_8765_4321)
            );
            exits.fetch_add(1, Ordering::Relaxed);
            Ok(ExitCompletion::Continue)
        }
        other => unexpected(other),
    });
    assert_eq!(exits.load(Ordering::Relaxed), 1);
    let sysenter = cpu.vcpu.get_msrs(&[0x176]).expect("get MSR");
    assert_eq!(sysenter[0].value, 0x1234_0000_8765_4321);

    // A reserved EFER bit: the handler agrees with the hardware and re-raises #GP.
    (regs.rcx, regs.rdx, regs.rax) = (0xC000_0080, 1 << 8, 0x500);
    cpu.vcpu.set_x86_regs(&regs).expect("regs");
    let log = Mutex::new(Vec::new());
    run_ok(&mut cpu, |exit| match exit {
        VcpuExitReason::Msr(m) => {
            assert_eq!(m.index, 0xC000_0080);
            Ok(ExitCompletion::InjectException {
                vector: 13,
                error_code: Some(0),
                payload: 0,
            })
        }
        other => collect_vectors(&log, other),
    });
    assert_eq!(log.lock().expect("log").last(), Some(&(PORT_VECTOR, 13)));

    // mov eax, [rbx] through a non-canonical pointer is not an MSR access.
    guest.program(&[0x8B, 0x03]);
    regs.rbx = 0x1234_0000_0000_0000;
    cpu.vcpu.set_x86_regs(&regs).expect("regs");
    let log = Mutex::new(Vec::new());
    run_ok(&mut cpu, |exit| collect_vectors(&log, exit));
    assert_eq!(
        *log.lock().expect("log"),
        [(PORT_ERROR, CODE as u32), (PORT_VECTOR, 13)]
    );
}

#[test]
fn triple_fault_is_fatal_even_for_continue() {
    let guest = Guest::new(config(1));
    let mut cpu = guest.vcpu(0);
    guest.program(&[0x0F, 0x0B]);
    let mut sregs = cpu.vcpu.get_x86_sregs().expect("sregs");
    sregs.idtr.limit = 0;
    cpu.vcpu.set_x86_sregs(&sregs).expect("set sregs");
    let err = run(&mut cpu, |_| Ok(ExitCompletion::Continue)).unwrap_err();
    assert!(err.to_string().contains("triple fault"), "{err}");
}
