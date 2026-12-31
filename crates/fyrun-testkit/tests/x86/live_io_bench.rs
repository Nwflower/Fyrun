//! Deterministic live I/O benchmark evidence checks. Only the ignored test boots a guest.
use fyrun_host::{ContainedProcess, ProcessSpec};
use fyrun_testkit::process::{ManagedChild, ProcessCpuSample, is_pid_alive};
use fyrun_testkit::x86::live_io_report::{
    BlockReads, Engine, Guest, IDLE_MS, Identity, Metric::*, ORDER, PORT_READS, Probe, READS,
    Statistic, Trial, Window,
};
use fyrun_testkit::x86::{LiveIoConfig, LiveIoReport, Verdict, run_live_io_bench};
use std::io::{BufRead, BufReader};
use std::time::Duration;

fn config() -> LiveIoConfig {
    LiveIoConfig {
        kernel: "linux".into(),
        initrd: "hd-media-initrd.gz".into(),
        reims: "fyrun.exe".into(),
        qemu: "qemu-system-x86_64.exe".into(),
        output: ".debug/e006.json".into(),
        memory_mib: 512,
        vcpus: 2,
    }
}

fn window() -> Window {
    let probe = Probe {
        host_cpu_pct: 35.,
        free_ram_gib: 8.,
        contaminated: false,
    };
    Window {
        before: probe.clone(),
        after: probe,
        samples: 10,
        peak_net_background_cpu_pct: 35.,
        contaminated: false,
        contaminated_samples: 0,
        exclusive: true,
        host: Identity {
            cpu: "fixture".into(),
            power_plan: "fixed".into(),
            windows: 19045,
            sha256: ["a", "b", "c", "d"].map(|s| s.repeat(64)),
        },
    }
}

fn reads(ns: u64) -> BlockReads {
    BlockReads {
        latency_ns: vec![ns; READS],
        wall_ns: ns * READS as u64,
    }
}

fn matrix() -> Vec<Trial> {
    ORDER
        .into_iter()
        .enumerate()
        .map(|(i, engine)| {
            let k = if engine == Engine::FyRun { 1 } else { 2 };
            Trial {
                engine,
                pid: 42 + i as u32,
                confirmed_dead_after_drop: true,
                boot_ms: 3000. * k as f64,
                idle_cpu_ms: 300. * k as f64,
                idle_wall_ms: IDLE_MS as f64,
                window: window(),
                whpx_warnings: vec![],
                guest: Guest {
                    nvme: reads(20_000 * k),
                    virtio_blk: reads(40_000 / k),
                    port_reads: PORT_READS,
                    port_wall_ns: PORT_READS * 3000 * k,
                },
            }
        })
        .collect()
}

#[test]
fn percentiles_are_per_operation_and_units_are_exact() {
    let mut block = reads(1_024_000);
    block.latency_ns = (1..=READS as u64).rev().map(|n| n * 1000).collect();
    let metric = block.metric("nvme").unwrap();
    let s = metric.latency_us;
    assert_eq!(s.count, 1024);
    // SampleSummary indexes ceil(p * (n - 1)).
    assert_eq!(
        (s.min, s.p50, s.p95, s.p99, s.max),
        (1., 513., 973., 1014., 1024.)
    );
    assert_eq!(metric.iops, 976.5625);
    assert_eq!(metric.throughput_mib_s, metric.iops / 256.);
    let s = Statistic::measure([105., 95., 100.]).unwrap();
    assert_eq!((s.median, s.spread_pct), (100., 10.));
    assert!((s.cv_pct - 4.0824829046).abs() < 1e-9);
}

#[test]
fn idle_wait_uses_the_first_complete_sample_and_its_cpu_counter() {
    let start = 4321.;
    for retries in [0, 1, 16] {
        let mut calls = 0;
        let end = Trial::idle_end(start, IDLE_MS, |delay| {
            let expected = if calls == 0 { IDLE_MS } else { 1 };
            assert_eq!(delay, Duration::from_millis(expected));
            let elapsed = if calls < retries { 29_999.7 } else { 30_000. };
            calls += 1;
            Ok(ProcessCpuSample {
                wall_ms: start + elapsed,
                total_cpu_ms: f64::from(calls),
                ..Default::default()
            })
        })
        .unwrap();
        assert_eq!(calls, retries + 1);
        assert_eq!(end.wall_ms - start, IDLE_MS as f64);
        assert_eq!(end.total_cpu_ms, f64::from(calls));
    }
}

#[test]
fn stalled_idle_clock_exhausts_the_tail_budget_and_short_evidence_is_rejected() {
    let mut calls = 0;
    let result = Trial::idle_end(0., IDLE_MS, |_| {
        calls += 1;
        assert!(calls <= 17);
        Ok(ProcessCpuSample {
            wall_ms: 29_999.7,
            ..Default::default()
        })
    });
    assert_eq!(calls, 17);
    assert!(result.is_err());
    let mut trials = matrix();
    trials[0].idle_wall_ms = 29_999.7;
    assert!(LiveIoReport::build(config(), trials).is_err());
}

#[test]
fn markers_only_require_their_own_line_to_be_complete() {
    for log in [
        "READY\npartial_next",
        "READY\r\npartial_next",
        "other\nREADY\n",
    ] {
        assert!(Guest::has_marker(log, "READY"), "{log:?}");
    }
    for log in [
        "READY",
        "other\nREADY",
        "READY\r",
        "NOT READY\n",
        "READY!\n",
        "REA\rDY\n",
    ] {
        assert!(!Guest::has_marker(log, "READY"), "{log:?}");
    }
}

#[test]
fn raw_serial_is_complete_ordered_and_bound_to_both_devices() {
    let data = " 10".repeat(READS);
    let log = format!(
        "kernel\nE006 READY\nE006 BUSY\nE006 NVME 12000{data}\n\
        E006 BLK 14000{data}\nE006 INB {PORT_READS} 300000000\nE006 DONE\n"
    );
    let guest = Guest::parse(&log).unwrap();
    assert_eq!(guest.nvme.wall_ns, 12000);
    assert_eq!(guest.virtio_blk.latency_ns.len(), READS);
    for bad in [
        String::new(),
        log.replace("E006 DONE", ""),
        log.replace("BLK", "NVME"),
        log.replace("READY", "READY\nE006 READY"),
        log.replace("BUSY", "DONE"),
        log.replace("12000", "10"),
        log.replace("INB 100000", "INB 99999"),
        log.replacen(" 10 ", " NaN ", 1),
        log.replacen(" 10 ", " 0 ", 1),
        log.replacen(" 10 ", " ", 1),
        log.replace("300000000", "0"),
    ] {
        assert!(Guest::parse(&bad).is_err());
    }
}

#[test]
fn ratio_directions_and_json_to_markdown_roundtrip() {
    let r = LiveIoReport::build(config(), matrix()).unwrap();
    assert_eq!(r.verdict, Verdict::Clean);
    assert_eq!(r.reims.sample_count, 3);
    assert_eq!(r.reims.metrics[&IdleCpuMsPerSec].median, 10.);
    assert_eq!(r.reims.metrics[&IdleCorePct].median, 1.);
    assert_eq!(r.reims.metrics[&PortMeanUs].median, 3.);
    let ratios = &r.comparison.as_ref().unwrap().reims_speedup;
    assert_eq!(ratios.len(), 13);
    for key in [
        BootMs,
        IdleCpuMsPerSec,
        IdleCorePct,
        NvmeIops,
        NvmeP50Us,
        NvmeP95Us,
        NvmeP99Us,
        PortExitsPerSec,
        PortMeanUs,
    ] {
        assert_eq!(ratios[&key], 2., "{key:?}");
    }
    for key in [BlkIops, BlkP50Us, BlkP95Us, BlkP99Us] {
        assert_eq!(ratios[&key], 0.5, "{key:?}");
    }
    let json = serde_json::to_string_pretty(&r).unwrap();
    assert!(json.contains("\"verdict\": \"CLEAN\""));
    let decoded: LiveIoReport = serde_json::from_str(&json).unwrap();
    let md = decoded.markdown();
    assert_eq!(md, r.markdown());
    assert_eq!(
        md,
        LiveIoReport::build(decoded.config, decoded.trials)
            .unwrap()
            .markdown()
    );
    assert!(md.contains("FyRun | QEMU WHPX"));
    assert!(md.contains("2.00000×") && md.contains("0.50000×"));
}

#[test]
fn import_never_trusts_a_forged_verdict_or_ratio() {
    let mut raw = serde_json::to_value(LiveIoReport::build(config(), matrix()).unwrap()).unwrap();
    raw["comparison"]["reims_speedup"]["boot_ms"] = 999.into();
    let report: LiveIoReport = serde_json::from_value(raw.clone()).unwrap();
    assert_eq!(report.comparison.unwrap().reims_speedup[&BootMs], 2.);
    raw["trials"][3]["window"]["exclusive"] = false.into();
    let report: LiveIoReport = serde_json::from_value(raw.clone()).unwrap();
    assert_eq!(report.verdict, Verdict::Contaminated);
    assert!(report.comparison.is_none());
    raw["schema_version"] = 2.into();
    assert!(serde_json::from_value::<LiveIoReport>(raw).is_err());
}

#[test]
fn reject_nonfinite_zero_empty_truncated_or_unverified_samples() {
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0., -1.] {
        assert!(Statistic::measure([1., bad, 1.]).is_err());
        let mut m = matrix();
        m[4].idle_cpu_ms = bad;
        assert!(LiveIoReport::build(config(), m).is_err());
    }
    assert!(Statistic::measure([f64::MAX; 3]).is_err());
    assert!(LiveIoReport::build(config(), vec![]).is_err());
    let bad_cases: [fn(&mut Trial); 9] = [
        |t| t.guest.nvme.latency_ns.clear(),
        |t| t.guest.virtio_blk.latency_ns[0] = 0,
        |t| t.guest.port_reads = 0,
        |t| t.idle_wall_ms -= 1.,
        |t| t.confirmed_dead_after_drop = false,
        |t| t.engine = Engine::FyRun,
        |t| t.window.host.power_plan.push('!'),
        |t| t.window.host.sha256.swap(0, 1),
        |t| t.boot_ms = f64::NAN,
    ];
    for change in bad_cases {
        let mut m = matrix();
        change(&mut m[1]);
        assert!(LiveIoReport::build(config(), m).is_err());
    }
    let mut cfg = config();
    cfg.memory_mib = 1024;
    assert!(LiveIoReport::build(cfg, matrix()).is_err());
}

#[test]
fn reject_one_noisy_window_even_if_external_flag_is_clean() {
    assert!(window().clean());
    let cases: [fn(&mut Window); 12] = [
        |w| w.before.host_cpu_pct = 35.001,
        |w| w.after.host_cpu_pct = -0.1,
        |w| w.after.free_ram_gib = 7.99,
        |w| w.before.free_ram_gib = f64::NAN,
        |w| w.after.free_ram_gib = f64::INFINITY,
        |w| w.peak_net_background_cpu_pct = 36.,
        |w| w.peak_net_background_cpu_pct = f64::NAN,
        |w| w.contaminated = true,
        |w| w.before.contaminated = true,
        |w| w.samples = 0,
        |w| w.contaminated_samples = 1,
        |w| w.exclusive = false,
    ];
    for change in cases {
        let mut m = matrix();
        change(&mut m[5].window);
        let r = LiveIoReport::build(config(), m).unwrap();
        assert_eq!(r.verdict, Verdict::Contaminated);
        assert_eq!(r.qemu.verdict, Verdict::Contaminated);
        assert_eq!(r.reims.verdict, Verdict::Clean);
        assert!(r.comparison.is_none());
        assert!(r.markdown().contains("CONTAMINATED"));
        assert!(!r.markdown().contains('×'));
    }
}

#[test]
fn gate_includes_exact_spread_boundary_and_excludes_high_variance() {
    let mut m = matrix();
    m[0].boot_ms += 300.;
    assert_eq!(
        LiveIoReport::build(config(), m.clone()).unwrap().verdict,
        Verdict::Clean
    );
    m[0].boot_ms += 0.01;
    assert!(
        LiveIoReport::build(config(), m)
            .unwrap()
            .comparison
            .is_none()
    );
    let mut m = matrix();
    m[2].guest.nvme.wall_ns *= 2;
    assert!(
        LiveIoReport::build(config(), m)
            .unwrap()
            .comparison
            .is_none()
    );
}

#[test]
fn output_is_workspace_relative_and_never_a_disk_or_neighbor() {
    let mut cfg = config();
    assert!(cfg.output_path().unwrap().ends_with(".debug/e006.json"));
    for p in [
        "e006.json",
        "../other/.debug/e006.json",
        ".debug/../outside.json",
        ".debug/foo.raw",
        ".debug/vm:stream.json",
        ".debug/some.md",
    ] {
        cfg.output = p.into();
        assert!(cfg.output_path().is_err());
    }
}

#[test]
fn timeout_and_error_drop_reap_descendants() {
    let python = if cfg!(windows) { "python" } else { "python3" };
    let script = "import subprocess,sys,time; p=subprocess.Popen([sys.executable,'-B','-c','import time;time.sleep(30)']); print(p.pid,flush=True); time.sleep(30)";
    for timeout in [false, true] {
        let mut process = ContainedProcess::spawn(
            ProcessSpec::new(python)
                .args(["-B", "-c", script])
                .capture_output(true),
        )
        .unwrap();
        let pid = process.pid();
        let mut line = String::new();
        BufReader::new(process.take_stdout().unwrap())
            .read_line(&mut line)
            .unwrap();
        let descendant = line.trim().parse::<u32>().unwrap();
        assert!(is_pid_alive(pid) && is_pid_alive(descendant));
        if timeout {
            assert_eq!(
                process.wait_timeout(Duration::from_millis(10)).unwrap(),
                None
            );
            process.terminate().unwrap();
        } else {
            let fail = move || {
                let _guard = process;
                Guest::parse("E006 READY")
            };
            assert!(fail().is_err());
        }
        assert!(!is_pid_alive(pid) && !is_pid_alive(descendant));
    }
    let vm = ManagedChild::spawn(std::process::Command::new(python).args([
        "-B",
        "-c",
        "import time;time.sleep(30)",
    ]))
    .unwrap();
    let result = vm.wait_or_terminate(Duration::ZERO).unwrap();
    assert!(result.timed_out && result.confirmed_dead_after_drop);
}

#[test]
#[ignore = "requires exclusive Windows x86-64 WHPX quiet window and release fyrun"]
fn live_io_bench_fyrun_vs_qemu_whpx() {
    let cfg = LiveIoConfig::discover();
    let report = run_live_io_bench(&cfg).unwrap();
    println!("{}\nEXECUTED={}", report.markdown(), report.trials.len());
    assert_eq!(
        report.verdict,
        Verdict::Clean,
        "reject noisy live I/O evidence"
    );
    assert!(report.comparison.is_some());
}
