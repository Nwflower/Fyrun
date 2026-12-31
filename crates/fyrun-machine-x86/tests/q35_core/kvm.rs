use crate::common::kernel;
use fyrun_machine_x86::{Boot, Machine, Topology, X86GuestProfile, probe_kvm};
use fyrun_types::{GuestArch, VcpuRunControl, VmConfig, VmmError};
use std::time::{Duration, Instant};

fn topology() -> Topology {
    Topology::new(
        X86GuestProfile::LinuxGpu.blueprint(1).unwrap(),
        4 << 20,
        None,
    )
    .unwrap()
}
fn config(n: u16) -> VmConfig {
    VmConfig {
        arch: GuestArch::X86_64,
        vcpu_count: n,
        enable_x2apic: false,
        intercept_msr_gp: false,
        cpuid_policy: vec![],
    }
}

#[test]
fn reject_mismatch_before_opening_kvm() {
    assert!(matches!(
        Machine::kvm(topology(), config(2), Boot::Manual),
        Err(VmmError::InvalidConfig(_))
    ));
}

#[test]
fn kvm_direct_boot_reaches_q35_reset_port() {
    match probe_kvm() {
        Err(VmmError::HypervisorUnavailable(reason)) => {
            eprintln!("KVM unavailable: {reason}");
            return;
        }
        Ok(report) if !report.caps.split_irqchip => {
            eprintln!("split irqchip unavailable");
            return;
        }
        other => {
            other.unwrap();
        }
    }
    // mov edx,0xcf9; mov al,6; out dx,al
    let image = kernel::image(&[0xba, 0xf9, 0x0c, 0, 0, 0xb0, 6, 0xee]);
    let mut m = Machine::kvm(
        topology(),
        config(1),
        Boot::Linux {
            bzimage: &image,
            initrd: &[],
            cmdline: "",
        },
    )
    .unwrap();
    m.resume().unwrap();
    let start = Instant::now();
    while !m.is_stopped() && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(m.pause().unwrap(), VcpuRunControl::Reboot);
    m.close().unwrap();
}
