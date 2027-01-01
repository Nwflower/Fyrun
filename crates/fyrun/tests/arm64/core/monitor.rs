use super::*;
use fyrun_testkit::process::ManagedChild;
use serde_json::{Value, json};
use std::io::{self, BufRead, BufReader, Write};
use std::process::Command;

fn make_monitor_header(magic: u64, version: u32, own_cpus: u32, memory: u64) -> Vec<u8> {
    let mut buf = vec![0u8; 64];
    buf[8..16].copy_from_slice(&magic.to_le_bytes());
    buf[16..20].copy_from_slice(&version.to_le_bytes());
    buf[20..24].copy_from_slice(&own_cpus.to_le_bytes());
    buf[24..32].copy_from_slice(&memory.to_le_bytes());
    buf
}

#[test]
fn monitor_rejects_missing_bad_abi_and_unsupported_options() {
    let r = Rig::new();
    let mut asm = Asm::default();
    asm.psci(PSCI_SYSTEM_OFF);
    r.write_bin("off.bin", &asm.bytes());

    const MAGIC: u64 = 0x0072_6f74_696e_6f6d;
    const COUNTS: u32 = 0x2000;
    r.write_bin("short.bin", &[0u8; 16]);
    r.write_bin(
        "badmagic.bin",
        &make_monitor_header(0x1234, 8, COUNTS, 4096),
    );
    r.write_bin("v7.bin", &make_monitor_header(MAGIC, 7, COUNTS, 4096));
    r.write_bin("v9.bin", &make_monitor_header(MAGIC, 9, COUNTS, 4096));
    r.write_bin("nocounts.bin", &make_monitor_header(MAGIC, 8, 0, 4096));
    r.write_bin("validhdr.bin", &make_monitor_header(MAGIC, 8, COUNTS, 4096));

    // --monitor cannot be combined with explicit non-monitor engines.
    for eng in ["jit", "interp", "whp"] {
        let (_, err) = r.run_line(
            &format!("arm64 --image off.bin --memory-mib 32 --engine {eng} --monitor validhdr.bin"),
            2,
        );
        assert!(err.contains("--monitor cannot be combined"), "{eng}: {err}");
    }

    // Unsupported options with explicit --engine monitor always fail with exit 2 (no fallback).
    for flag in [
        "--load-state missing.snap",
        "--save-state-on-exit out.snap",
        "--trace-pc 0x100001000",
        "--trace-el0-svc 16",
        "--xnu-boot",
        "--pauth null",
        "--pauth impdef",
        "--budget 10",
        "--slice-budget 10",
        "--emit-jit-stats",
        "--telemetry-log tele.jsonl",
    ] {
        let (_, err) = r.run_line(
            &format!(
                "arm64 --image off.bin --memory-mib 32 --engine monitor --monitor validhdr.bin {flag}"
            ),
            2,
        );
        assert!(
            err.contains("does not support") || err.contains("rootstock"),
            "{flag}: {err}"
        );
    }

    let enabled = cfg!(all(windows, target_arch = "x86_64", feature = "rootstock"));
    let expected_code = if enabled { 1 } else { 2 };

    // Missing --monitor with no rootstock.bin beside the test binary fails explicitly.
    let (_, err) = r.run_line(
        "arm64 --image off.bin --memory-mib 32 --engine monitor",
        expected_code,
    );
    if enabled {
        assert!(err.contains("monitor image not found"), "{err}");
    } else {
        assert!(
            err.contains("rootstock") || err.contains("Windows"),
            "{err}"
        );
    }

    // Explicit bad monitor binaries fail with both --engine monitor and --engine auto.
    for (file, needle) in [
        ("missing.bin", "not found"),
        ("short.bin", "truncated"),
        ("badmagic.bin", "magic"),
        ("v7.bin", "ABI version 7"),
        ("v9.bin", "ABI version 9"),
        ("nocounts.bin", "COUNTS"),
    ] {
        for engine_flag in ["--engine monitor", "--engine auto"] {
            let (_, err) = r.run_line(
                &format!("arm64 --image off.bin --memory-mib 32 {engine_flag} --monitor {file}"),
                expected_code,
            );
            if enabled {
                assert!(err.contains(needle), "{engine_flag} {file}: {err}");
            } else {
                assert!(
                    err.contains("rootstock") || err.contains("Windows"),
                    "{err}"
                );
            }
        }
    }
}

#[test]
fn auto_falls_back_to_jit_without_monitor_image_and_logs_reason() {
    let r = Rig::new();
    let mut asm = Asm::default();
    asm.puts(10, 11, "AUTO-OK\n");
    asm.psci(PSCI_SYSTEM_OFF);
    r.write_bin("auto.bin", &asm.bytes());

    let (out, err) = r.run_line("arm64 --image auto.bin --memory-mib 32 --engine auto", 0);
    assert!(out.contains("AUTO-OK\n"), "{out}");
    assert!(
        err.contains("requested_engine=auto selected_engine=jit"),
        "{err}"
    );
    if cfg!(all(windows, target_arch = "x86_64", feature = "rootstock")) {
        assert!(err.contains("monitor image not found"), "{err}");
    } else {
        assert!(err.contains("reason="), "{err}");
    }

    let (_, err_trace) = r.run_line(
        "arm64 --image auto.bin --memory-mib 32 --engine auto --trace-pc 0x100001000",
        0,
    );
    assert!(
        err_trace.contains("requested_engine=auto selected_engine=jit"),
        "{err_trace}"
    );
    assert!(err_trace.contains("--trace-pc"), "{err_trace}");
}

#[test]
fn monitor_live_control_pause_snapshot_refusal_and_psci_exits() {
    if !cfg!(all(windows, target_arch = "x86_64", feature = "rootstock")) {
        eprintln!("SKIP: requires Windows x86-64 with feature 'rootstock'");
        return;
    }
    let Ok(monitor_bin) = std::env::var("FYRUN_TEST_MONITOR_BIN") else {
        eprintln!("SKIP: FYRUN_TEST_MONITOR_BIN is not set");
        return;
    };
    let r = Rig::new();

    // 1. Clean PSCI SYSTEM_OFF -> exit 0, and PSCI SYSTEM_RESET -> exit 10.
    let mut off = Asm::default();
    off.puts(10, 11, "MON-OFF\n");
    off.psci(PSCI_SYSTEM_OFF);
    r.write_bin("off.bin", &off.bytes());
    let (out, err) = r.check(
        &[
            "arm64",
            "--image",
            "off.bin",
            "--memory-mib",
            "64",
            "--engine",
            "monitor",
            "--monitor",
            &monitor_bin,
            "--timeout-secs",
            "15",
        ],
        0,
    );
    assert!(out.contains("MON-OFF\n"), "out={out:?} err={err}");
    assert!(err.contains("selected_engine=monitor"), "{err}");

    let mut reset = Asm::default();
    reset.psci(PSCI_SYSTEM_RESET);
    r.write_bin("reset.bin", &reset.bytes());
    r.check(
        &[
            "arm64",
            "--image",
            "reset.bin",
            "--memory-mib",
            "64",
            "--engine",
            "monitor",
            "--monitor",
            &monitor_bin,
            "--timeout-secs",
            "15",
        ],
        10,
    );

    // 2. Control plane: omits vm.load_state, rejects vm.snapshot.save with E_UNSUPPORTED,
    // supports status, pause/resume, and force shutdown.
    let mut spin = Asm::default();
    spin.wfi();
    spin.b_rel(-1);
    r.write_bin("spin.bin", &spin.bytes());
    let (stdin, mut tx) = io::pipe().unwrap();
    let (rx, stdout) = io::pipe().unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fyrun"));
    cmd.current_dir(&r.0)
        .args([
            "arm64",
            "--image",
            "spin.bin",
            "--cpus",
            "2",
            "--memory-mib",
            "64",
            "--engine",
            "monitor",
            "--monitor",
            &monitor_bin,
            "--control",
            "stdio",
            "--timeout-secs",
            "20",
        ])
        .stdin(stdin)
        .stdout(stdout)
        .stderr(fs::File::create(r.0.join("ctrl.err")).unwrap());
    let child = ManagedChild::spawn(&mut cmd).unwrap();
    let mut reader = BufReader::new(rx);
    let mut read_json = || -> Value {
        let mut line = String::new();
        assert_ne!(
            reader.read_line(&mut line).unwrap(),
            0,
            "unexpected RPC EOF"
        );
        serde_json::from_str(&line).unwrap()
    };
    assert_eq!(read_json()["event"], "ready");
    let mut rpc = |id: u64, method: &str, params: Value| -> Value {
        writeln!(
            tx,
            "{}",
            json!({"id": id, "method": method, "params": params})
        )
        .unwrap();
        tx.flush().unwrap();
        read_json()
    };
    let hello = rpc(1, "hello", Value::Null);
    assert!(
        hello["result"]
            .get("capabilities")
            .and_then(Value::as_array)
            .is_none_or(|caps| !caps.iter().any(|c| c == "vm.load_state")),
        "{hello}"
    );

    let status = rpc(2, "status", Value::Null);
    assert_eq!(status["result"]["state"], "running", "{status}");

    let pause = rpc(3, "vm.pause", Value::Null);
    assert_eq!(pause["result"]["state"], "paused", "{pause}");
    assert_eq!(rpc(4, "status", Value::Null)["result"]["state"], "paused");

    let snap = rpc(5, "vm.snapshot.save", json!({"path": "nope.snap"}));
    assert_eq!(snap["error"]["code"], "E_UNSUPPORTED", "{snap}");
    assert!(!r.0.join("nope.snap").exists());

    let resume = rpc(6, "vm.resume", Value::Null);
    assert_eq!(resume["result"]["state"], "running", "{resume}");
    assert_eq!(rpc(7, "status", Value::Null)["result"]["state"], "running");

    let stop = rpc(8, "shutdown", json!({"mode": "force"}));
    assert_eq!(stop["result"]["ok"], true, "{stop}");
    let outcome = child.wait_or_terminate(Duration::from_secs(15)).unwrap();
    let err = fs::read_to_string(r.0.join("ctrl.err")).unwrap();
    assert_eq!(outcome.exit_code, Some(0), "{err}");
}
