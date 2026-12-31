//! `amd64_profile` integration tests and live E001 empirical profiling runner.
//!
//! Default `cargo test --locked --workspace` runs fast deterministic checks without requiring
//! external disk images or hypervisor privileges. Invoke the live hardware/WHP/QEMU suite with:
//! `cargo test --locked -p fyrun-testkit --test amd64_profile -- --ignored --nocapture`

use std::path::{Path, PathBuf};

use fyrun_testkit::write_json_report;
use fyrun_testkit::x86::{
    Amd64BaselineSnapshot, IoBenchConfig, LINUX_BENCH_CMDLINE, VmBootCompareConfig,
    WhpOptionalExports, build_fyrun_command, build_qemu_command, decode_feature_bits, format_hr,
    parse_reims_log_str, parse_reims_log_suite, run_io_benchmark, run_vm_comparison,
    run_whp_benchmark,
};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."))
}

#[test]
fn reims_log_parser_extracts_all_bottleneck_counters() {
    let sample = "\
reims-ctl 0.1.0 started macos-tahoe at 2026-12-05 02:24:12 -0700
2026-12-05T09:24:12.722306Z qemu: -accel whpx: warning: WHPX: Failed to get performance monitoring features, hr=80370300
2026-12-05T09:24:12.737946Z qemu: -accel whpx: warning: WHPX: Hyper-V refuses the TSC deadline timer's register, hr=80370309: the guest is offered no TSC deadline timer
2026-12-05T09:24:13.542923Z qemu: warning: reims-graphics-pci: no pre-fault of the pool: the hypervisor has no WHvAdviseGpaRange
reims-vgpu: rt-diag frames: 3098 presented after the first; over-copies a frame mean 10.62 worst 154; over an import mean 7.55 worst 109; bytes mean 144335 worst 46114152; submissions mean 6.94 worst 362; frames of 0, 1-9, 10-99, 100+ over-copies: [975, 1615, 471, 37]
reims-vgpu: rt-diag completed handlers on rt's completion thread: 30432 run, p50 0.008 ms, p99 0.041 ms, max 0.331 ms, over 1 ms 0, over 16 ms 0; the longest's releases: none
reims-vgpu: degradation counts: no-copy-buffers 1335, pipeline-create-replies 2062, pipeline-create-replies-over-16ms 18, pipeline-create-reply-max-ns 43211500, pipeline-create-reply-ns 1837869700, pool-take-wait-max-ns 1303100, pool-take-wait-ns 17107400, pool-take-waits 57, rt-copied-sync-cpu-ns 106185100, rt-imports 1000, rt-imports-copied 244, rt-imports-pointer 756, rt-over-copies 38000, rt-over-copies-host-memory 35000, rt-over-copies-pitch 3000, rt-over-copy-bytes 500000000, rt-presents 3099, rt-surface-pages-answer-max-ns 1500000, rt-surface-pages-answer-ns 25000000, rt-surface-pages-answers 400
";
    let parsed = parse_reims_log_str("qemu.1.log", sample);
    assert_eq!(parsed.whpx_warnings.len(), 2);
    assert_eq!(parsed.no_prefault_warnings.len(), 1);
    let frames = parsed.frames.expect("frames parsed");
    assert_eq!(frames.presented_after_first, 3098);
    assert_eq!(frames.over_copy_buckets, [975, 1615, 471, 37]);
    let handlers = parsed.completed_handlers.expect("handlers parsed");
    assert_eq!(handlers.run, 30_432);
    assert!((handlers.p99_ms - 0.041).abs() < 1e-6);

    let d = &parsed.degradation;
    assert_eq!(d.no_copy_buffers, 1335);
    assert_eq!(d.rt_imports, 1000);
    assert_eq!(d.rt_imports_pointer, 756);
    assert_eq!(d.rt_imports_copied, 244);
    assert!((d.rt_imports_copied_ratio - 0.244).abs() < 1e-9);
    assert_eq!(d.rt_over_copies, 38_000);
    assert_eq!(d.rt_presents, 3099);
    assert_eq!(d.pool_take_waits, 57);
    assert_eq!(d.pipeline_create_replies, 2062);
    assert_eq!(d.rt_surface_pages_answers, 400);
    assert_eq!(d.rt_copied_sync_cpu_ns, 106_185_100);
}

#[test]
fn qemu_and_reims_command_parity_enforced() {
    let cfg = VmBootCompareConfig::standard(
        PathBuf::from("images/debian-netboot-amd64/linux"),
        PathBuf::from("images/debian-netboot-amd64/initrd.gz"),
        repo_root().join(".debug/oracle/amd64"),
    );
    let serial = cfg.scratch_dir.join("parity_test.log");
    let q_cmd = build_qemu_command(Path::new("qemu-system-x86_64.exe"), &cfg, &serial);
    let r_cmd = build_fyrun_command(Path::new("fyrun.exe"), &cfg, &serial);

    let q_args: Vec<String> = q_cmd
        .get_args()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    let r_args: Vec<String> = r_cmd
        .get_args()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();

    assert!(q_args.contains(&LINUX_BENCH_CMDLINE.to_owned()));
    assert!(r_args.contains(&LINUX_BENCH_CMDLINE.to_owned()));
    assert!(q_args.windows(2).any(|w| w == ["-m", "512M"]));
    assert!(r_args.windows(2).any(|w| w == ["--memory-mib", "512"]));
    assert!(q_args.windows(2).any(|w| w == ["-smp", "2"]));
    assert!(r_args.windows(2).any(|w| w == ["--cpus", "2"]));
}

#[test]
fn io_benchmark_runs_cleanly_in_debug_dir() {
    let scratch = repo_root().join(".debug/oracle/amd64/integration_io_smoke");
    let cfg = IoBenchConfig {
        file_size_mib: 1,
        rand_read_ops: 16,
        rand_write_ops: 16,
        durable_fsync_ops: 4,
        direct_read_ops: 8,
    };
    let report = run_io_benchmark(&scratch, &cfg).expect("io smoke");
    assert_eq!(report.rand_read_4k_cached.ops, 16);
    assert!(report.rand_read_4k_cached.latency_us.p99 >= report.rand_read_4k_cached.latency_us.p50);
    assert!(report.rand_write_4k_fsync.latency_us.p50 > 0.0);
    let _ = std::fs::remove_dir(&scratch);
}

#[test]
fn whp_feature_decoding_and_win10_p001_detection() {
    let bits = decode_feature_bits(0b0100_1111);
    assert_eq!(bits, (true, true, true, true, false, false, true));
    let win10 = WhpOptionalExports {
        advise_gpa_range: false,
        map_gpa_range2: false,
        reset_partition: false,
        register_partition_doorbell_event: true,
        unregister_partition_doorbell_event: true,
        create_notification_port: false,
    };
    assert!(win10.has_win10_doorbell_unique_match_bug());
    let win11 = WhpOptionalExports {
        create_notification_port: true,
        ..win10
    };
    assert!(!win11.has_win10_doorbell_unique_match_bug());
    assert_eq!(format_hr(-0x7fc8_fd00_i32), "0x80370300");
}

#[test]
#[ignore = "live WHP + NVMe + QEMU/fyrun + macOS log profiling runner for E001"]
fn run_live_e001_amd64_whpx_baseline() {
    let root = repo_root();
    let scratch_dir = root.join(".debug/oracle/amd64");
    std::fs::create_dir_all(&scratch_dir).expect("create .debug/oracle/amd64");

    // 1. Live WHP capabilities, Win10 19045 register/doorbell probes, and 2,000-iter VM-Exit bench.
    let whp = run_whp_benchmark(2_000).expect("live WHP benchmark");
    assert!(whp.capabilities.hypervisor_present);
    assert_eq!(whp.exit_classes.len(), 5);
    for cls in &whp.exit_classes {
        assert_eq!(cls.iterations, 2_000);
        println!(
            "[WHP] {:<14} p50={:6.2}us p95={:6.2}us p99={:6.2}us mean={:6.2}us rate={:9.1}/s",
            cls.exit_class,
            cls.latency_us.p50,
            cls.latency_us.p95,
            cls.latency_us.p99,
            cls.latency_us.mean,
            cls.exits_per_sec,
        );
    }
    println!(
        "[WHP] TscDeadline ({}) set={} get={} refused={} | Doorbell single_slot_ok={} reg={} unreg={} win10_bug={}",
        whp.tsc_deadline.lapic_mode,
        whp.tsc_deadline.set_hr_hex,
        whp.tsc_deadline.get_hr_hex,
        whp.tsc_deadline.refused,
        whp.doorbell.single_slot_ok,
        whp.doorbell.register_hr_hex,
        whp.doorbell.unregister_hr_hex,
        whp.doorbell.unique_match_bug_detected,
    );

    // 2. Live host NVMe 4K random I/O and durable fsync baseline.
    let io = run_io_benchmark(&scratch_dir, &IoBenchConfig::default()).expect("live IO bench");
    for m in [
        &io.rand_read_4k_cached,
        &io.rand_write_4k_cached,
        &io.rand_write_4k_fsync,
    ] {
        println!(
            "[IO ] {:<22} iops={:9.1} p50={:8.2}us p95={:8.2}us p99={:8.2}us",
            m.name, m.iops, m.latency_us.p50, m.latency_us.p95, m.latency_us.p99,
        );
    }
    if let Some(direct) = &io.rand_read_4k_direct {
        println!(
            "[IO ] {:<22} iops={:9.1} p50={:8.2}us p95={:8.2}us p99={:8.2}us",
            direct.name,
            direct.iops,
            direct.latency_us.p50,
            direct.latency_us.p95,
            direct.latency_us.p99,
        );
    }

    // 3. Parse real macOS VM logs (read-only) when FYRUN_MACOS_VM_DIR is provided.
    let Some(mac_vm_dir) = std::env::var_os("FYRUN_MACOS_VM_DIR").map(PathBuf::from) else {
        eprintln!(
            "SKIP run_live_e001_amd64_whpx_baseline: set FYRUN_MACOS_VM_DIR, FYRUN_TEST_IMAGES_DIR, FYRUN_QEMU_X86, and FYRUN_BIN"
        );
        return;
    };
    let log_dir = mac_vm_dir.join("logs");
    let reims_logs = parse_reims_log_suite(&log_dir).expect("parse macOS VM logs");
    println!(
        "[LOG] {} files: presents={} imports={} pointer={} copied={} ({:.2}%) over_copies={} over_copy_bytes={} pool_waits={} pipelines={}",
        reims_logs.logs.len(),
        reims_logs.total_presents,
        reims_logs.total_rt_imports,
        reims_logs.total_rt_imports_pointer,
        reims_logs.total_rt_imports_copied,
        reims_logs.aggregate_copied_ratio * 100.0,
        reims_logs.total_rt_over_copies,
        reims_logs.total_rt_over_copy_bytes,
        reims_logs.total_pool_take_waits,
        reims_logs.total_pipeline_create_replies,
    );

    // 4. Live same-machine Debian netboot comparison (alternated 2 rounds, 0 zombies).
    let Some(images_dir) = std::env::var_os("FYRUN_TEST_IMAGES_DIR").map(PathBuf::from) else {
        eprintln!("SKIP VM comparison: set FYRUN_TEST_IMAGES_DIR (linux, initrd.gz)");
        return;
    };
    let Some(qemu_bin) = std::env::var_os("FYRUN_QEMU_X86")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            let exe = format!("qemu-system-x86_64{}", std::env::consts::EXE_SUFFIX);
            std::env::split_paths(&std::env::var_os("PATH")?)
                .map(|p| p.join(&exe))
                .find(|p| p.is_file())
        })
    else {
        eprintln!("SKIP VM comparison: set FYRUN_QEMU_X86 or add qemu-system-x86_64 to PATH");
        return;
    };
    let Some(fyrun_bin) = std::env::var_os("FYRUN_BIN")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
    else {
        eprintln!("SKIP VM comparison: set FYRUN_BIN to the release fyrun executable");
        return;
    };
    let cfg = VmBootCompareConfig::standard(
        images_dir.join("linux"),
        images_dir.join("initrd.gz"),
        scratch_dir.clone(),
    );
    let targets = vec![
        ("qemu-whpx-r1", false, qemu_bin.clone()),
        ("fyrun-whp-r1", true, fyrun_bin.clone()),
        ("qemu-whpx-r2", false, qemu_bin),
        ("fyrun-whp-r2", true, fyrun_bin),
    ];
    let vm_compare = run_vm_comparison(&cfg, &targets).expect("live VM boot comparison");
    for r in &vm_compare.runs {
        assert!(
            r.confirmed_dead_after_drop,
            "zero-zombie guarantee violated for {}",
            r.label
        );
        println!(
            "[VM ] {:<22} init={:?}ms idle_prompt={:?}ms idle_cpu={:6.2}ms/s (k={:5.2} u={:5.2}) dead={}",
            r.label,
            r.init_marker_ms.map(|v| (v * 10.0).round() / 10.0),
            r.idle_marker_ms.map(|v| (v * 10.0).round() / 10.0),
            r.idle_cpu_ms_per_sec,
            r.idle_delta_kernel_ms,
            r.idle_delta_user_ms,
            r.confirmed_dead_after_drop,
        );
    }

    let snapshot = Amd64BaselineSnapshot {
        schema_version: 1,
        whp,
        io,
        reims_logs,
        vm_compare,
    };
    let out_path = scratch_dir.join("e001_raw.json");
    write_json_report(&out_path, &snapshot).expect("write e001_raw.json");
    println!("[OUT] Saved raw snapshot to {}", out_path.display());
}
