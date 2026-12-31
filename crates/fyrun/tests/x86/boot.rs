//! Integration tests for the pure-workspace `fyrun probe` and `fyrun boot` CLI.

use std::fs::{self, File};
#[cfg(all(windows, target_arch = "x86_64"))]
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use fyrun_testkit::process::ManagedChild;

struct Rig(PathBuf);

impl Rig {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join(".debug/tmp");
        fs::create_dir_all(&root).expect("create .debug/tmp");
        let path = root.join(format!(
            "cli-boot-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).expect("create rig dir");
        Self(path)
    }

    fn spawn(&self, args: &[&str], stdin: Stdio) -> ManagedChild {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_fyrun"));
        cmd.current_dir(&self.0)
            .args(args)
            .stdin(stdin)
            .stdout(File::create(self.0.join("out")).expect("create out"))
            .stderr(File::create(self.0.join("err")).expect("create err"));
        ManagedChild::spawn(&mut cmd).expect("spawn fyrun")
    }

    fn run(&self, args: &[&str], stdin: Stdio, expected_code: i32) -> (String, String) {
        let outcome = self
            .spawn(args, stdin)
            .wait_or_terminate(Duration::from_secs(30))
            .expect("wait fyrun");
        let stdout = fs::read_to_string(self.0.join("out")).expect("read out");
        let stderr = fs::read_to_string(self.0.join("err")).expect("read err");
        assert!(
            outcome.confirmed_dead_after_drop,
            "child {} survived teardown",
            outcome.pid
        );
        assert!(!outcome.timed_out, "timed out: {stderr}");
        assert_eq!(
            outcome.exit_code,
            Some(expected_code),
            "stdout={stdout:?}\nstderr={stderr:?}"
        );
        (stdout, stderr)
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("kept {}", self.0.display());
        } else if let Err(e) = fs::remove_dir_all(&self.0) {
            eprintln!("remove {:?}: {e}", self.0);
        }
    }
}

/// 4 KiB reset-vector ROM that writes `BOOT\n` to COM1 (0x3F8) and executes `cli; hlt`.
#[cfg(all(windows, target_arch = "x86_64"))]
fn com1_banner_rom() -> Vec<u8> {
    let mut fw = vec![0xFFu8; 4096];
    let mut code = Vec::new();
    // mov dx, 0x3f8
    code.extend_from_slice(&[0xBA, 0xF8, 0x03]);
    for &b in b"BOOT\n" {
        // mov al, b; out dx, al
        code.extend_from_slice(&[0xB0, b, 0xEE]);
    }
    // cli; hlt
    code.extend_from_slice(&[0xFA, 0xF4]);
    let entry = 4096 - 64;
    fw[entry..entry + code.len()].copy_from_slice(&code);
    // Reset vector at 0xFFF0: jmp rel8 back to 0xFFC0 (-50 = 0xCE).
    let reset = 4096 - 16;
    fw[reset..reset + 2].copy_from_slice(&[0xEB, 0xCE]);
    fw
}

/// 4 KiB reset-vector ROM that executes `cli; hlt`.
#[cfg(all(windows, target_arch = "x86_64"))]
fn cli_hlt_rom() -> Vec<u8> {
    let mut fw = vec![0xFFu8; 4096];
    fw[4080..4082].copy_from_slice(&[0xFA, 0xF4]);
    fw
}

#[test]
fn boot_help_and_validation_errors() {
    let r = Rig::new("validate");
    let (_, help) = r.run(&["boot", "--help"], Stdio::null(), 0);
    for needle in [
        "fyrun boot",
        "--virtio-transport",
        "--control",
        "--cloud-init-user-data",
        "VirtIO-PCI",
    ] {
        assert!(help.contains(needle), "missing {needle:?} in:\n{help}");
    }

    // Legacy MMIO transport must be rejected cleanly with exit 2.
    let (_, mmio_err) = r.run(
        &["boot", "--kernel", "k", "--virtio-transport", "mmio"],
        Stdio::null(),
        2,
    );
    assert!(mmio_err.contains("VirtIO-PCI"), "{mmio_err}");

    // Only a valid boot request should reach the platform check.
    #[cfg(not(all(windows, target_arch = "x86_64")))]
    {
        let (_, err) = r.run(&["boot", "--kernel", "k"], Stdio::null(), 3);
        assert!(err.contains("requires Windows x64"), "{err}");
    }

    // Reject malformed stdio endpoints.
    r.run(
        &["run", "--kernel", "k", "--control", "stdio:invalid"],
        Stdio::null(),
        2,
    );

    // Conflicting and missing boot sources.
    r.run(&["boot"], Stdio::null(), 2);
    r.run(
        &["boot", "--kernel", "k", "--firmware-code", "fw"],
        Stdio::null(),
        2,
    );
    r.run(
        &["boot", "--kernel", "k", "--firmware-vars", "vars"],
        Stdio::null(),
        2,
    );

    // Zero memory / invalid CPU count / >4 virtio-blk disks.
    r.run(
        &["boot", "--kernel", "k", "--memory-mib", "0"],
        Stdio::null(),
        2,
    );
    r.run(&["boot", "--kernel", "k", "--cpus", "9"], Stdio::null(), 2);
    r.run(
        &[
            "boot", "--kernel", "k", "--disk", "d1", "--disk", "d2", "--disk", "d3", "--disk",
            "d4", "--disk", "d5",
        ],
        Stdio::null(),
        2,
    );
    r.run(
        &[
            "boot",
            "--kernel",
            "k",
            "--disk",
            "d1",
            "--disk",
            "d2",
            "--disk",
            "d3",
            "--disk",
            "d4",
            "--cloud-init-user-data",
            "user",
        ],
        Stdio::null(),
        2,
    );
}

#[cfg(all(windows, target_arch = "x86_64"))]
#[test]
fn probe_exits_zero() {
    let r = Rig::new("probe");
    let (stdout, stderr) = r.run(&["probe"], Stdio::null(), 0);
    assert!(
        stdout.contains("WHP probe ok:"),
        "stdout={stdout:?} stderr={stderr:?}"
    );
}

#[cfg(all(windows, target_arch = "x86_64"))]
#[test]
fn boot_serial_log_appends_and_suppresses_stdout() {
    let r = Rig::new("serial-append");
    let fw_path = r.0.join("fw.bin");
    let log_path = r.0.join("logs/nested/serial.log");
    fs::write(&fw_path, com1_banner_rom()).expect("write fw");
    let fw = fw_path.to_str().expect("utf8 fw path");
    let log = log_path.to_str().expect("utf8 log path");

    for run_idx in 1..=2 {
        let (stdout, stderr) = r.run(
            &[
                "boot",
                "--firmware-code",
                fw,
                "--memory-mib",
                "32",
                "--quiet-serial",
                "--serial-log",
                log,
                "--expect",
                "BOOT",
                "--timeout-secs",
                "10",
            ],
            Stdio::null(),
            0,
        );
        assert!(stdout.is_empty(), "run {run_idx} leaked stdout: {stdout:?}");
        assert!(
            stderr.contains("stopped: reason=ExpectedMatched"),
            "run {run_idx} stderr: {stderr}"
        );
    }

    let combined = fs::read_to_string(&log_path).expect("read serial log");
    let count = combined.matches("BOOT").count();
    assert_eq!(count, 2, "expected appended BOOT twice, got: {combined:?}");
}

#[cfg(all(windows, target_arch = "x86_64"))]
#[test]
fn boot_control_stdio_ready_forwards_rpc_and_shutdown() {
    use serde_json::Value;

    let r = Rig::new("stdio");
    let fw_path = r.0.join("fw.bin");
    let log_path = r.0.join("serial.log");
    let req_path = r.0.join("requests.jsonl");
    fs::write(&fw_path, com1_banner_rom()).expect("write fw");

    let mut req = File::create(&req_path).expect("create requests");
    writeln!(req, r#"{{"id":1,"method":"hello"}}"#).expect("write hello");
    writeln!(req, r#"{{"id":2,"method":"status"}}"#).expect("write status");
    writeln!(req, r#"{{"id":3,"method":"forward.list"}}"#).expect("write forward.list");
    writeln!(
        req,
        r#"{{"id":4,"method":"shutdown","params":{{"mode":"force"}}}}"#
    )
    .expect("write shutdown");
    drop(req);

    let fw = fw_path.to_str().expect("utf8 fw path");
    let log = log_path.to_str().expect("utf8 log path");
    let stdin = Stdio::from(File::open(&req_path).expect("open requests"));
    let (stdout, stderr) = r.run(
        &[
            "boot",
            "--firmware-code",
            fw,
            "--memory-mib",
            "32",
            "--port-forward",
            "127.0.0.1:0:8080",
            "--control",
            "stdio",
            "--serial-log",
            log,
            "--timeout-secs",
            "15",
        ],
        stdin,
        0,
    );

    assert!(
        !stdout.contains("BOOT"),
        "serial output leaked onto stdio control channel: {stdout:?}"
    );
    let lines: Vec<Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("bad JSON {l:?}: {e}")))
        .collect();
    assert!(
        lines.len() >= 6,
        "expected >=6 lines, got: {stdout}\n{stderr}"
    );

    // Line 0 must be `ready` with bound ephemeral host port > 0.
    let ready = &lines[0];
    assert_eq!(ready["event"], "ready", "{ready}");
    assert_eq!(ready["protocol"], 1, "{ready}");
    let ready_fwds = ready["forwards"].as_array().expect("ready forwards array");
    assert_eq!(ready_fwds.len(), 1, "{ready}");
    let host = ready_fwds[0]["host"].as_str().expect("host addr");
    let port: u16 = host
        .strip_prefix("127.0.0.1:")
        .expect("loopback host")
        .parse()
        .expect("numeric port");
    assert!(port > 0, "ephemeral port must be resolved before ready");
    assert_eq!(ready_fwds[0]["guest"], 8080);

    let find = |id: i64| {
        lines
            .iter()
            .find(|v| v["id"] == id)
            .unwrap_or_else(|| panic!("missing response id={id} in {stdout}"))
    };
    assert_eq!(find(1)["result"]["protocol"], 1);
    assert!(find(2)["result"]["state"].is_string());
    assert_eq!(find(3)["result"]["forwards"][0]["host"], host);
    assert_eq!(find(4)["result"]["mode"], "force");

    // Final line must be terminal `state=stopped`.
    let last = lines.last().expect("last line");
    assert_eq!(last["event"], "state", "{last}");
    assert_eq!(last["state"], "stopped", "{last}");
    assert!(
        stderr.contains("stopped: reason="),
        "missing summary line: {stderr}"
    );
}

#[cfg(all(windows, target_arch = "x86_64"))]
#[test]
fn boot_timeout_exits_three() {
    let r = Rig::new("timeout");
    let fw_path = r.0.join("hlt.bin");
    fs::write(&fw_path, cli_hlt_rom()).expect("write hlt");
    let fw = fw_path.to_str().expect("utf8 fw path");
    let (_, stderr) = r.run(
        &[
            "boot",
            "--firmware-code",
            fw,
            "--memory-mib",
            "32",
            "--non-interactive",
            "--quiet-serial",
            "--timeout-secs",
            "1",
        ],
        Stdio::null(),
        3,
    );
    assert!(stderr.contains("stopped: reason=Timeout"), "{stderr}");
}

#[test]
fn version_flags_print_fyrun_version() {
    let r = Rig::new("version");
    let expected = format!("fyrun {}\n", env!("CARGO_PKG_VERSION"));
    for flag in ["--version", "-V", "version"] {
        let (stdout, stderr) = r.run(&[flag], Stdio::null(), 0);
        assert_eq!(stdout, expected, "flag={flag} stderr={stderr}");
        assert!(stderr.is_empty(), "flag={flag} stderr={stderr}");
    }
    let (_, help) = r.run(&["--help"], Stdio::null(), 0);
    assert!(help.contains("fyrun --version"), "{help}");
}
