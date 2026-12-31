use fyrun_testkit::arm64::hw_mmu_probe::{measure_hw_mmu_probe, verify_zero_vmexit_pf_refill};
use fyrun_types::VmmError;
use std::time::Instant;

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

#[cfg(all(windows, target_arch = "x86_64"))]
#[test]
#[ignore = "requires a live WHP partition; unavailable hardware is an error"]
fn translated_memory_fault_and_remap() -> Result<(), VmmError> {
    use fyrun_testkit::arm64::hw_mmu_probe::verify_translated_memory;
    for size in [4096, 16384] {
        for readonly in [false, true] {
            let proof = verify_translated_memory(size, readonly)?;
            assert_eq!(proof.pf_count, 2 + u64::from(readonly));
            assert_eq!(proof.host_vm_exits, 1);
            println!("WHP translated granule={size} readonly={readonly} {proof:?}");
        }
    }
    Ok(())
}

/// Requires the x86_64-unknown-none core library. The guest uses no
/// Linux runtime. rust-lld emits a flat, fixed-address image from no_std Rust.
#[cfg(all(windows, target_arch = "x86_64"))]
#[test]
#[ignore = "requires live WHP and rustup target add x86_64-unknown-none"]
fn standalone_monitor() -> Result<(), Box<dyn std::error::Error>> {
    use fyrun_testkit::arm64::hw_mmu_probe::verify_monitor_image;
    use std::{fs, path::Path, process::Command};
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = root.join("../../.debug/monitor");
    fs::create_dir_all(&out)?;
    let file = out.join(format!("monitor-{}.bin", std::process::id()));
    let status = Command::new("rustc")
        .current_dir(root.join("monitor"))
        .args([
            "--edition=2024",
            "--target=x86_64-unknown-none",
            "-Cpanic=abort",
            "-Copt-level=s",
            "-Cno-redzone=yes",
            "-Crelocation-model=static",
            "-Dwarnings",
            "-Clink-arg=--oformat=binary",
            "-Clink-arg=-Tlayout.ld",
            "main.rs",
            "-o",
        ])
        .arg(&file)
        .status()?;
    assert!(status.success(), "monitor build failed: {status}");
    let image = fs::read(&file)?;
    fs::remove_file(file)?;
    println!("monitor bytes={}", image.len());
    assert!(matches!(
        verify_monitor_image(4096, false, &image[..image.len() - 1]),
        Err(VmmError::InvalidConfig(_))
    ));
    let mut incompatible = image.clone();
    incompatible[8] ^= 1;
    assert!(matches!(
        verify_monitor_image(4096, false, &incompatible),
        Err(VmmError::InvalidConfig(_))
    ));
    // Enter the partition and force a failed OUT before READY. The four
    // fresh partitions below also exercise teardown after a live error.
    let mut interrupted = image.clone();
    interrupted[24..26].copy_from_slice(&[0xe6, 0xef]);
    assert!(matches!(
        verify_monitor_image(4096, false, &interrupted),
        Err(VmmError::Device(message)) if message.contains("invalid completion")
            && message.contains("unexpected exit")
    ));
    for size in [4096, 16384] {
        for readonly in [false, true] {
            let proof = verify_monitor_image(size, readonly, &image)?;
            let baseline =
                fyrun_testkit::arm64::hw_mmu_probe::verify_translated_memory(size, readonly)?;
            assert_eq!(proof.pf_count, baseline.pf_count);
            assert_eq!(proof.host_vm_exits, 1);
            assert_eq!(proof.checksum, baseline.checksum);
            println!("WHP standalone granule={size} readonly={readonly} {proof:?}");
            for depth in 2..=4 {
                for sub in (0..size).step_by(4096) {
                    let mixed = fyrun_testkit::arm64::hw_mmu_probe::verify_mixed(
                        &image, size, depth, readonly, sub,
                    )?;
                    assert_eq!(mixed.pf_count, proof.pf_count);
                    assert_eq!(mixed.host_vm_exits, 1);
                    println!(
                        "WHP mixed granule={size} depth={depth} readonly={readonly} sub={sub} {mixed:?}"
                    );
                }
            }
        }
        fyrun_testkit::arm64::hw_mmu_probe::verify_rejections(&image, size)?;
        println!("WHP rejected granule={size} unknown-site unaligned cross-page device bad-table");
    }
    Ok(())
}
