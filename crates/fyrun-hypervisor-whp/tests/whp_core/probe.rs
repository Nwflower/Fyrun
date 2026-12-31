#![cfg(all(windows, target_arch = "x86_64"))]
#[test]
fn live_real_mode_out_and_halt() {
    let _slot = crate::common::serialize_vms();
    for _ in 0..2 {
        let report = fyrun_hypervisor_whp::probe().unwrap();
        eprintln!("{report:?}");
        assert_eq!(report.basic, fyrun_hypervisor_whp::ProbeExit::Halt);
        assert_eq!(report.caps.local_apic_emulation, report.xapic.is_some());
    }
}
