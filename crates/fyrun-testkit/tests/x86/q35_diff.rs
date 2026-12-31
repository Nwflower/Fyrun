//! `oracle_q35_diff` tests: PCIe parity differential, 4K storage
//! micro-oracle, transactional snapshot determinism, and live WHP OVMF profiling.

use std::path::PathBuf;
use std::sync::Arc;

use fyrun_testkit::x86::{
    OwnedTempDir, Q35_BLOCK_SIZE, Q35_ORACLE_SCHEMA_VERSION, Q35OracleReport, Q35PciDiffResult,
    Q35PciObserved, Q35StorageConfig, attach_phase2_devices, diff_q35_pci, q35_phase2_expectations,
    run_q35_snapshot_bench, run_q35_storage_suite,
};

const VALID_BARS: [(u8, u64); 6] = [
    (0x03, 0x9100_0000),
    (0x05, 0x9101_0000),
    (0x06, 0x9102_0000),
    (0x07, 0x9103_0000),
    (0x08, 0x9104_0000),
    (0x0a, 0x9105_0000),
];

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."))
}

fn tmp_root() -> PathBuf {
    repo_root().join(".debug/tmp")
}

fn observed_from_expectations() -> Vec<Q35PciObserved> {
    q35_phase2_expectations()
        .into_iter()
        .map(|exp| {
            let base = VALID_BARS
                .iter()
                .find(|(slot, _)| *slot == exp.slot)
                .map(|(_, base)| *base)
                .expect("slot BAR base");
            Q35PciObserved {
                slot: exp.slot,
                vid: exp.vid,
                did: exp.did,
                bar0_gpa: base,
                cmd: 0x0006,
            }
        })
        .collect()
}

fn assert_summary_ordered(summary: &fyrun_testkit::SampleSummary) {
    assert!(summary.count > 0);
    assert!(summary.min.is_finite() && summary.min >= 0.0);
    for value in [
        summary.mean,
        summary.p50,
        summary.p95,
        summary.p99,
        summary.max,
    ] {
        assert!(value.is_finite(), "non-finite summary: {summary:?}");
    }
    assert!(summary.min <= summary.p50);
    assert!(summary.p50 <= summary.p95);
    assert!(summary.p95 <= summary.p99);
    assert!(summary.p99 <= summary.max);
}

fn assert_mismatch(diff: &Q35PciDiffResult, slot: u8, check: &str) {
    assert!(!diff.passed, "expected failure for {check}");
    assert!(
        diff.mismatches
            .iter()
            .any(|m| m.slot == slot && m.check == check),
        "missing {slot:#x} {check}: {:?}",
        diff.mismatches
    );
}

fn assert_json_close(a: &serde_json::Value, b: &serde_json::Value) {
    match (a, b) {
        (serde_json::Value::Number(x), serde_json::Value::Number(y)) => {
            let (x, y) = (x.as_f64().unwrap(), y.as_f64().unwrap());
            assert!((x - y).abs() <= 1e-9 * y.abs().max(1.0), "{x} vs {y}");
        }
        (serde_json::Value::Array(xs), serde_json::Value::Array(ys)) => {
            assert_eq!(xs.len(), ys.len());
            for (x, y) in xs.iter().zip(ys) {
                assert_json_close(x, y);
            }
        }
        (serde_json::Value::Object(xs), serde_json::Value::Object(ys)) => {
            assert_eq!(xs.len(), ys.len());
            for (key, x) in xs {
                assert_json_close(x, ys.get(key).expect("report key"));
            }
        }
        _ => assert_eq!(a, b),
    }
}

fn assert_report_roundtrip(parsed: &Q35OracleReport, original: &Q35OracleReport) {
    assert_json_close(
        &serde_json::to_value(parsed).expect("parsed json"),
        &serde_json::to_value(original).expect("original json"),
    );
}

#[test]
fn q35_pci_parity_positive_six_devices() {
    let expected = q35_phase2_expectations();
    assert_eq!(expected.len(), 6);
    let diff = diff_q35_pci(&expected, &observed_from_expectations());
    assert!(diff.passed, "unexpected mismatches: {:?}", diff.mismatches);
    assert_eq!(diff.checked, 6);
    assert!(diff.mismatches.is_empty());
}

#[test]
fn q35_pci_parity_reports_itemized_mismatches() {
    let expected = q35_phase2_expectations();

    let mut obs = observed_from_expectations();
    obs.iter_mut().find(|o| o.slot == 0x05).unwrap().cmd = 0x0002;
    assert_mismatch(&diff_q35_pci(&expected, &obs), 0x05, "cmd_mse_bme");

    let mut obs = observed_from_expectations();
    let net_bar = obs.iter().find(|o| o.slot == 0x03).unwrap().bar0_gpa;
    obs.iter_mut().find(|o| o.slot == 0x06).unwrap().bar0_gpa = net_bar;
    assert_mismatch(&diff_q35_pci(&expected, &obs), 0x03, "bar_overlap");

    let mut obs = observed_from_expectations();
    let nvme = obs.iter_mut().find(|o| o.slot == 0x0a).unwrap();
    nvme.vid = 0x8086;
    nvme.did = 0x1234;
    assert_mismatch(&diff_q35_pci(&expected, &obs), 0x0a, "identity");

    let mut obs = observed_from_expectations();
    obs.retain(|o| o.slot != 0x08);
    obs.iter_mut().find(|o| o.slot == 0x05).unwrap().bar0_gpa = 0x9101_0100;
    let diff = diff_q35_pci(&expected, &obs);
    assert_mismatch(&diff, 0x08, "presence");
    assert_mismatch(&diff, 0x05, "bar0_alignment");

    let mut obs = observed_from_expectations();
    obs.iter_mut().find(|o| o.slot == 0x03).unwrap().bar0_gpa = 0;
    assert_mismatch(&diff_q35_pci(&expected, &obs), 0x03, "bar0_nonzero");

    let mut obs = observed_from_expectations();
    obs.push(Q35PciObserved {
        slot: 0x0b,
        vid: 0x1b36,
        did: 0x0010,
        bar0_gpa: 0x9106_0000,
        cmd: 0x0006,
    });
    assert_mismatch(&diff_q35_pci(&expected, &obs), 0x0b, "unexpected_device");
}

#[test]
fn q35_storage_4k_micro_oracle_raw_and_qcow2_integrity() {
    let parent = OwnedTempDir::create(&tmp_root(), "q35_storage_test").expect("owned temp parent");
    let scratch = parent.path().join("scratch");
    let cfg = Q35StorageConfig {
        image_size_bytes: 1 << 20,
        ops: 64,
        flush_ops: 2,
        seed: 0x1234_5678_9abc_def1,
    };
    let start = std::time::Instant::now();
    let benches = run_q35_storage_suite(&scratch, &cfg).expect("storage suite");
    let elapsed = start.elapsed();
    assert_eq!(benches.len(), 2);
    assert_eq!(benches[0].backend, "raw");
    assert_eq!(benches[1].backend, "qcow2");
    for bench in &benches {
        assert_eq!(bench.ops, 64);
        assert_eq!(bench.block_size, Q35_BLOCK_SIZE);
        assert!(bench.integrity_ok, "integrity failure: {bench:?}");
        assert_eq!(bench.integrity_mismatches, 0);
        assert!(bench.reopen_ok, "durable reopen failure: {bench:?}");
        assert_eq!(bench.reopen_mismatches, 0);
        assert!(bench.read_iops > 0.0 && bench.read_iops.is_finite());
        assert!(bench.write_iops > 0.0 && bench.write_iops.is_finite());
        assert_eq!(bench.read_latency_us.count, 64);
        assert_eq!(bench.write_latency_us.count, 64);
        assert_eq!(bench.flush_latency_us.count, 2);
        assert_summary_ordered(&bench.read_latency_us);
        assert_summary_ordered(&bench.write_latency_us);
        assert_summary_ordered(&bench.flush_latency_us);
    }
    if scratch.exists() {
        let leftovers: Vec<PathBuf> = std::fs::read_dir(&scratch)
            .expect("read scratch")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .collect();
        assert!(leftovers.is_empty(), "leftover temp entries: {leftovers:?}");
    }
    eprintln!(
        "q35 storage 64 ops raw/qcow2 elapsed={elapsed:?} raw_r_p99={:.1}us raw_w_p99={:.1}us qcow_r_p99={:.1}us qcow_w_p99={:.1}us",
        benches[0].read_latency_us.p99,
        benches[0].write_latency_us.p99,
        benches[1].read_latency_us.p99,
        benches[1].write_latency_us.p99
    );
}

struct FrozenClock;

impl fyrun_devices::pc::VirtualClock for FrozenClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

#[test]
fn q35_mock_snapshot_determinism_and_report_roundtrip() {
    let topology = fyrun_machine_x86::Topology::new(
        fyrun_machine_x86::X86GuestProfile::LinuxGpu
            .blueprint(1)
            .expect("blueprint"),
        4 << 20,
        None,
    )
    .expect("topology");
    let options = fyrun_machine_x86::PlatformOptions {
        clock: Arc::new(FrozenClock),
        ..Default::default()
    };
    let mut machine = fyrun_machine_x86::Machine::with_platform(
        topology,
        Arc::new(fyrun_hypervisor::MockHypervisorVm::default()),
        fyrun_machine_x86::Boot::Manual,
        options,
    )
    .expect("mock machine");
    attach_phase2_devices(&mut machine).expect("attach 6 devices");
    let bench =
        run_q35_snapshot_bench(&mut machine, 3, "mock-hypervisor", false).expect("snapshot bench");
    assert_eq!(
        (bench.cycles, bench.save_ms.count, bench.restore_ms.count),
        (3, 6, 3)
    );
    assert!(bench.deterministic, "save1 != save2 after restore");
    assert_eq!(bench.mismatched_bytes, 0);
    assert!(bench.first_mismatch_offset.is_none());
    assert!(bench.last_mismatch_offset.is_none());
    assert!(bench.drift_fields.is_empty());
    assert!(bench.snapshot_bytes >= 4 << 20);
    assert_summary_ordered(&bench.save_ms);
    assert_summary_ordered(&bench.restore_ms);

    let report = Q35OracleReport {
        schema_version: Q35_ORACLE_SCHEMA_VERSION,
        platform: "mock-hypervisor".into(),
        boot_to_shell_ms: None,
        pci_diff: diff_q35_pci(&q35_phase2_expectations(), &observed_from_expectations()),
        storage: vec![],
        snapshot: Some(bench),
    };
    let owned = OwnedTempDir::create(&tmp_root(), "q35_report_test").expect("owned report dir");
    let path = owned.path().join("report.json");
    fyrun_testkit::write_json_report(&path, &report).expect("write report");
    let body = std::fs::read_to_string(&path).expect("read report");
    let parsed: Q35OracleReport = serde_json::from_str(&body).expect("parse report");
    assert_report_roundtrip(&parsed, &report);
    drop(owned);
    assert!(!path.exists());
    machine.close().expect("close machine");
}

#[cfg(all(windows, target_arch = "x86_64"))]
#[test]
fn q35_whp_live_ovmf_boot_pci_and_snapshot_oracle() {
    use fyrun_testkit::x86::{Q35WhpConfig, run_q35_whp_oracle};
    use std::time::Duration;

    let Some(firmware_dir) = std::env::var_os("FYRUN_OVMF_DIR").map(PathBuf::from) else {
        eprintln!(
            "SKIP q35_whp_live_ovmf_boot_pci_and_snapshot_oracle: set FYRUN_OVMF_DIR to a directory containing OVMF_CODE_4M.fd and OVMF_VARS_4M.fd"
        );
        return;
    };
    let code = firmware_dir.join("OVMF_CODE_4M.fd");
    let vars = firmware_dir.join("OVMF_VARS_4M.fd");
    if !code.is_file() || !vars.is_file() {
        assert!(
            std::env::var("FYRUN_ALLOW_MISSING_OVMF").as_deref() == Ok("1")
                || std::env::var("REIMS_ALLOW_MISSING_OVMF").as_deref() == Ok("1"),
            "missing OVMF CODE/VARS pair in {firmware_dir:?}"
        );
        eprintln!("SKIP q35_whp_live_ovmf_boot_pci_and_snapshot_oracle: missing firmware pair");
        return;
    }
    let owned = OwnedTempDir::create(&tmp_root(), "q35_whp_test").expect("owned whp dir");
    let report_path = owned.path().join("report.json");
    let scratch_dir = owned.path().join("scratch");
    let config = Q35WhpConfig {
        firmware_dir,
        report_path: report_path.clone(),
        scratch_dir: scratch_dir.clone(),
        ram_bytes: 128 << 20,
        boot_timeout: Duration::from_secs(30),
        snapshot_cycles: 1,
        storage: Q35StorageConfig {
            ops: 64,
            flush_ops: 1,
            ..Default::default()
        },
    };
    let report = run_q35_whp_oracle(&config).expect("live WHP Q35 oracle");
    assert!(
        report.pci_diff.passed,
        "PCI parity mismatches: {:#?}",
        report.pci_diff.mismatches
    );
    assert_eq!(report.pci_diff.checked, 6);
    let boot_ms = report.boot_to_shell_ms.expect("boot-to-shell ms");
    assert!(boot_ms.is_finite() && boot_ms > 0.0);
    let snapshot = report.snapshot.as_ref().expect("snapshot bench");
    assert_eq!(
        (
            snapshot.cycles,
            snapshot.save_ms.count,
            snapshot.restore_ms.count
        ),
        (1, 2, 1)
    );
    if snapshot.deterministic {
        assert_eq!(snapshot.mismatched_bytes, 0);
        assert!(snapshot.first_mismatch_offset.is_none());
        assert!(snapshot.drift_fields.is_empty());
    } else {
        // Field-level parser permits only verified live-WHP timer fields: TSC MSR,
        // LAPIC IRR1 pending timer vector bit, and LAPIC timer current count.
        assert!(
            snapshot.mismatched_bytes <= 13,
            "unexpected live drift: {snapshot:?}"
        );
        assert!(!snapshot.drift_fields.is_empty());
        for field in &snapshot.drift_fields {
            assert!(
                matches!(
                    field.as_str(),
                    "cpu0.msr.tsc"
                        | "cpu0.lapic.irr1_timer_pending"
                        | "cpu0.lapic.timer_current_count"
                ),
                "unexpected drift field {field}"
            );
        }
    }
    assert!(snapshot.snapshot_bytes >= 128 << 20);
    assert_summary_ordered(&snapshot.save_ms);
    assert_summary_ordered(&snapshot.restore_ms);
    assert_eq!(report.storage.len(), 2);
    for bench in &report.storage {
        assert!(bench.integrity_ok, "storage integrity failed: {bench:?}");
        assert!(bench.reopen_ok, "storage reopen failed: {bench:?}");
    }
    assert!(report_path.is_file(), "report JSON must be written");
    let body = std::fs::read_to_string(&report_path).expect("read report");
    let parsed: Q35OracleReport = serde_json::from_str(&body).expect("parse report");
    assert_report_roundtrip(&parsed, &report);
    eprintln!(
        "Q35 WHP live: boot_to_shell={boot_ms:.1}ms pci_passed={} snapshot_p50={:.2}ms snapshot_p99={:.2}ms restore_p50={:.2}ms det={} mismatched_bytes={} drift_fields={:?} offsets={:?}..{:?} bytes={} storage={}",
        report.pci_diff.passed,
        snapshot.save_ms.p50,
        snapshot.save_ms.p99,
        snapshot.restore_ms.p50,
        snapshot.deterministic,
        snapshot.mismatched_bytes,
        snapshot.drift_fields,
        snapshot.first_mismatch_offset,
        snapshot.last_mismatch_offset,
        snapshot.snapshot_bytes,
        report
            .storage
            .iter()
            .map(|b| format!(
                "{}:r_p99={:.1}us,w_p99={:.1}us,r_iops={:.0},reopen={}",
                b.backend, b.read_latency_us.p99, b.write_latency_us.p99, b.read_iops, b.reopen_ok
            ))
            .collect::<Vec<_>>()
            .join(",")
    );
    drop(owned);
    assert!(!report_path.exists());
    assert!(!scratch_dir.exists());
}
