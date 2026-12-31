//! Feed rare exit records to a real WHP vCPU without requiring a particular
//! host to generate an unsupported feature or a faulting SYSENTER read.
#![cfg(test)]
use super::*;
use crate::WhpVm;
use fyrun_hypervisor::HypervisorVcpu;
use fyrun_types::{GuestArch, MsrEntry, VmConfig};

struct Unexpected;
impl VcpuExitHandler for Unexpected {
    fn on_exit(&self, _: u32, reason: VcpuExitReason) -> Result<ExitCompletion, VmmError> {
        panic!("unexpected callback {reason:?}");
    }
}

fn fixture() -> (WhpVm, WhpVcpu) {
    let vm = WhpVm::create(VmConfig {
        arch: GuestArch::X86_64,
        vcpu_count: 1,
        enable_x2apic: false,
        intercept_msr_gp: true,
        cpuid_policy: Vec::new(),
    })
    .unwrap();
    let (cpu, _) = WhpVcpu::create(vm.shared.clone(), 0).unwrap();
    (vm, cpu)
}

#[test]
fn fatal_exits_bypass_handler() {
    let (_vm, cpu) = fixture();
    for reason in [
        WHvRunVpExitReasonUnsupportedFeature,
        WHvRunVpExitReasonInvalidVpRegisterValue,
        WHvRunVpExitReasonUnrecoverableException,
    ] {
        let exit = WHV_RUN_VP_EXIT_CONTEXT {
            ExitReason: reason,
            ..Default::default()
        };
        assert!(matches!(
            cpu.dispatch(&Unexpected, &exit),
            Err(VmmError::HypervisorOp { .. })
        ));
    }
}

#[test]
fn faulting_rdmsr_returns_full_shadow_and_advances_once() {
    let (_vm, mut cpu) = fixture();
    for index in [0x175, 0x176] {
        let value = 0x1234_0000_8765_4321;
        cpu.set_msrs(&[MsrEntry { index, value }]).unwrap();
        cpu.shared
            .part
            .set_u64s("RCX", 0, &[WHvX64RegisterRcx], [index.into()])
            .unwrap();
        let mut gp = WHV_VP_EXCEPTION_CONTEXT {
            ExceptionType: 13,
            InstructionByteCount: 2,
            ..Default::default()
        };
        gp.InstructionBytes[..2].copy_from_slice(&[0x0f, 0x32]);
        let vp = WHV_VP_EXIT_CONTEXT {
            Rip: 0x1234,
            ..Default::default()
        };
        assert_eq!(cpu.exception(&Unexpected, &vp, &gp), Ok(None));
        let r = cpu.get_x86_regs().unwrap();
        assert_eq!(
            (r.rdx, r.rax, r.rip),
            (value >> 32, value & 0xffff_ffff, 0x1236)
        );
        gp.ExceptionInfo.AsUINT32 = 2;
        assert!(cpu.exception(&Unexpected, &vp, &gp).is_err());
        assert_eq!(cpu.get_x86_regs().unwrap(), r);
    }
}

#[test]
fn reflection_never_replaces_pending_event() {
    let (_vm, mut cpu) = fixture();
    let original = X86PendingEvent::Exception {
        vector: 6,
        error_code: None,
        payload: 0,
    };
    cpu.set_pending_event(original).unwrap();
    let gp = WHV_VP_EXCEPTION_CONTEXT {
        ExceptionType: 13,
        ..Default::default()
    };
    let err = cpu
        .exception(&Unexpected, &WHV_VP_EXIT_CONTEXT::default(), &gp)
        .unwrap_err();
    assert!(err.to_string().contains("pending"));
    assert_eq!(cpu.get_pending_event(), Ok(original));
}
