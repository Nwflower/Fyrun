use std::time::Instant;
use vmm_contracts::VmmError;
use vmm_oracle::arm64::hw_mmu_probe::{measure_hw_mmu_probe, verify_zero_vmexit_pf_refill};

#[test]
fn hw_mmu_monitor_zero_vmexit_pf_refill() -> Result<(), VmmError> {
    let start = Instant::now();
    let proof = match verify_zero_vmexit_pf_refill() {
        Err(VmmError::Unsupported(reason)) => {
            eprintln!("SKIP E008: {reason}");
            return Ok(());
        }
        result => result?,
    };
    assert_eq!(proof.pf_count, 64);
    assert_eq!(proof.checksum, 2080);
    assert_eq!(proof.host_vm_exits, 1);
    println!("E008 {proof:?} elapsed={:?}", start.elapsed());
    Ok(())
}

#[test]
#[ignore = "E008 live WHP timing sample"]
fn hw_mmu_monitor_e008_probe() -> Result<(), VmmError> {
    let proof = verify_zero_vmexit_pf_refill()?;
    println!("E008 {proof:?}");
    let report = measure_hw_mmu_probe()?;
    for (name, sample, n, exits) in [
        ("MOV", report.mov, 2_000_000, 1),
        ("#PF", report.refill, 4096, 1),
        ("OUT", report.vmexit, 1000, 1001),
        ("CR3", report.cr3, 4096, 1),
    ] {
        assert_eq!(sample.operations, n);
        assert_eq!(sample.host_vm_exits, exits);
        println!(
            "{name} {sample:?} ns/op={:.4} cycles/op={:.4}",
            sample.ns_per_op(),
            sample.cycles_per_op()
        );
    }
    println!("vmexit_over_pf_ratio={:.4}", report.vmexit_over_pf_ratio);
    Ok(())
}
