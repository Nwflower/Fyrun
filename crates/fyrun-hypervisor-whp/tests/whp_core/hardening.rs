#![cfg(all(windows, target_arch = "x86_64"))]

use crate::common::*;
use fyrun_hypervisor_whp::{HypervisorVm, WhpVm};
use fyrun_types::{ExitCompletion, MsrEntry, VcpuExitReason, VmmError};

#[test]
fn fresh_avx_restore_and_xsave_round_trip() {
    let _slot = serialize_vms();
    let vm = WhpVm::create(config(1)).unwrap();
    let mut cpu = vm.create_vcpu(0).unwrap();
    let mut s = cpu.vcpu.get_x86_sregs().unwrap();
    assert_eq!(s.cr4 & (1 << 18), 0);
    s.cr4 |= 1 << 18;
    s.xcr0 = 7;
    cpu.vcpu.set_x86_sregs(&s).unwrap();
    assert_eq!(cpu.vcpu.get_x86_sregs().unwrap(), s);
    let blob = cpu.vcpu.get_xsave().unwrap();
    assert!(blob.len() >= 512);
    cpu.vcpu.set_xsave(&blob).unwrap();
    assert_eq!(cpu.vcpu.get_xsave().unwrap(), blob);
}

#[test]
fn stopped_smp_tsc_transfer() -> Result<(), VmmError> {
    let _slot = serialize_vms();
    let mut vm = WhpVm::create(config(2))?;
    let mut cpus = [vm.create_vcpu(0)?, vm.create_vcpu(1)?];
    vm.with_suspended_time(|frozen| {
        println!("partition time suspended={frozen}");
        for cpu in &mut cpus {
            let base = 1 << 40;
            let mut entries = vec![MsrEntry {
                index: 0x10,
                value: base,
            }];
            match cpu.vcpu.get_msrs(&[0x3b]) {
                Ok(adjust) => entries.extend(adjust),
                Err(VmmError::HypervisorOp { detail, .. })
                    if detail.contains("0x80370309") || detail.contains("0xc0350005") =>
                {
                    println!("TSC_ADJUST unavailable: {detail}")
                }
                Err(e) => return Err(e),
            }
            cpu.vcpu.set_msrs(&entries)?;
            let tsc = cpu.vcpu.get_msrs(&[0x10])?[0].value;
            assert!((base..base * 2).contains(&tsc));
            if frozen {
                assert_eq!(tsc, cpu.vcpu.get_msrs(&[0x10])?[0].value);
            }
            if let Some(adjust) = entries.get(1) {
                assert_eq!(cpu.vcpu.get_msrs(&[0x3b])?[0], *adjust);
            }
        }
        Ok(())
    })
}

#[test]
fn intercepts_new_default_leaves() {
    let guest = Guest::new(config(1));
    let mut cpu = guest.vcpu(0);
    guest.program(&[0x0f, 0xa2]);
    for leaf in [4, 0xd, 0x1a, 0x4000_0010, 0x8000_0021] {
        let mut regs = start_regs(0);
        regs.rax = u64::from(leaf);
        regs.rcx = 2;
        cpu.vcpu.set_x86_regs(&regs).unwrap();
        run_ok(&mut cpu, |exit| match exit {
            VcpuExitReason::Cpuid(c) if (c.leaf, c.subleaf) == (leaf, 2) => {
                Ok(ExitCompletion::CpuidResult {
                    eax: 0x5566,
                    ebx: 0,
                    ecx: 0,
                    edx: 0,
                })
            }
            other => unexpected(other),
        });
        assert_eq!(
            cpu.vcpu.get_x86_regs().unwrap().rax,
            0x5566,
            "leaf {leaf:#x}"
        );
    }
}

#[test]
fn guest_sysenter_wrmsr_rdmsr_round_trip() {
    let mut cfg = config(1);
    cfg.intercept_msr_gp = true;
    let slot = serialize_vms();
    let vm = WhpVm::create(cfg).unwrap();
    let forced = vm.sysenter_intercepts();
    println!("forced SYSENTER exits={forced}");
    let guest = Guest::with_vm(slot, std::sync::Arc::new(vm));
    let mut cpu = guest.vcpu(0);
    guest.program(&[0x0f, 0x30, 0x31, 0xc0, 0x31, 0xd2, 0x0f, 0x32]);
    for (index, high) in [
        (0x175, 0xffff_8000),
        (0x176, 0xffff_8000),
        (0x176, 0x1234_0000),
    ] {
        let mut regs = start_regs(0);
        regs.rcx = index;
        regs.rax = 0x1234;
        regs.rdx = high;
        cpu.vcpu.set_x86_regs(&regs).unwrap();
        run_ok(&mut cpu, |exit| match exit {
            VcpuExitReason::Msr(m) if m.is_write => Ok(ExitCompletion::Continue),
            other => unexpected(other),
        });
        let got = cpu.vcpu.get_x86_regs().unwrap();
        let full = regs.rdx << 32 | regs.rax;
        assert_eq!(cpu.vcpu.get_msrs(&[index as u32]).unwrap()[0].value, full);
        assert_eq!(got.rax, regs.rax);
        if forced || high == 0xffff_8000 {
            assert_eq!(got.rdx, regs.rdx);
        } else {
            // Win10 19045 answers this noncanonical read without a VM exit.
            println!("native noncanonical SYSENTER read high={:#x}", got.rdx);
            assert!(got.rdx == 0 || got.rdx == regs.rdx);
        }
    }
}
