//! Check both completion paths on a live partition with CPUID.01H intercepted.
#![cfg(all(windows, target_arch = "x86_64"))]

use crate::common::*;
use vmm_contracts::{CpuidEntry, ExitCompletion, VcpuExitReason, VmmError};

const X2APIC: u32 = 1 << 21;
const DEADLINE: u32 = 1 << 24;
const MARKER: u32 = 1 << 9;

#[test]
fn handler_and_policy_obey_the_same_partition_caps() -> Result<(), VmmError> {
    for enabled in [false, true] {
        let mut cfg = config(1);
        cfg.enable_x2apic = enabled;
        let bits = X2APIC | DEADLINE | MARKER;
        cfg.cpuid_policy.push(CpuidEntry {
            leaf: 1,
            subleaf: 0,
            eax: 1,
            ebx: 2,
            ecx: bits,
            edx: 4,
        });
        let guest = Guest::new(cfg);
        let caps = guest.vm.caps();
        let x2 = enabled && caps.local_apic_emulation && caps.x2apic_emulation;
        let expected =
            MARKER | (u32::from(x2) << 21) | (u32::from(caps.tsc_deadline_supported) << 24);
        let mut cpu = guest.vcpu(0);
        guest.program(&[0x0f, 0xa2]);
        for completion in [
            ExitCompletion::Continue,
            ExitCompletion::CpuidResult {
                eax: 1,
                ebx: 2,
                ecx: bits,
                edx: 4,
            },
        ] {
            let mut regs = start_regs(0);
            regs.rax = 1;
            regs.rcx = 0xabcd;
            cpu.vcpu.set_x86_regs(&regs)?;
            run_ok(&mut cpu, |exit| match exit {
                VcpuExitReason::Cpuid(c) if c.leaf == 1 => Ok(completion),
                other => unexpected(other),
            });
            let regs = cpu.vcpu.get_x86_regs()?;
            assert_eq!(regs.rcx as u32 & bits, expected);
            assert_eq!((regs.rax, regs.rbx, regs.rdx), (1, 2, 4));
        }
    }
    Ok(())
}
