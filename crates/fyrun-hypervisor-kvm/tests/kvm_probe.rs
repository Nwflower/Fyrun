#![cfg(all(target_os = "linux", target_arch = "x86_64"))]
use fyrun_hypervisor_kvm::{ProbeExit, caps, probe};

#[test]
fn live_probe() {
    let caps = caps::probe_host_caps().unwrap();
    let report = probe().unwrap();
    println!("{report:?}");
    assert_eq!(report.caps, caps);
    assert!(caps.split_irqchip && !caps.reset_partition && caps.max_vcpus >= 2);
    assert_eq!(report.basic, ProbeExit::Halt);
    assert_eq!(report.outputs, [42, 43]);
}
