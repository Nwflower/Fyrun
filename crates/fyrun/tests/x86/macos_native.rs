//! CLI boundary and live guest probes, all under managed process trees.
mod osk;

use fyrun_testkit::process::ManagedChild;
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    path::PathBuf,
    process::{Command, Stdio},
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};

const BIN: &str = env!("CARGO_BIN_EXE_fyrun");
struct Rig(PathBuf);

impl Rig {
    fn new() -> Self {
        static ID: AtomicU32 = AtomicU32::new(0);
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join(format!(
                ".debug/tmp/cli-i-{}-{}",
                std::process::id(),
                ID.fetch_add(1, Ordering::Relaxed)
            ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn write(&self, name: &str, data: impl AsRef<[u8]>) {
        fs::write(self.0.join(name), data).unwrap();
    }
    fn spawn(&self, args: &[&str], stdin: Stdio) -> ManagedChild {
        let mut cmd = Command::new(BIN);
        cmd.current_dir(&self.0)
            .args(args)
            .stdin(stdin)
            .stdout(File::create(self.0.join("out")).unwrap())
            .stderr(File::create(self.0.join("err")).unwrap());
        ManagedChild::spawn(&mut cmd).unwrap()
    }
    fn finish(&self, child: ManagedChild, code: i32) -> String {
        let end = child.wait_or_terminate(Duration::from_secs(35)).unwrap();
        let err = fs::read_to_string(self.0.join("err")).unwrap();
        assert!(end.confirmed_dead_after_drop && !end.timed_out, "{err}");
        assert_eq!(end.exit_code, Some(code), "{err}");
        err
    }
    fn check(&self, args: &[&str], code: i32) -> String {
        self.finish(self.spawn(args, Stdio::null()), code)
    }
    fn parse_run(&self, args: &[&str], code: i32) -> String {
        // A missing library stops accepted input before opening a hypervisor or worker.
        let mut cmd = vec!["run", "--kernel", "unused", "--gpu-dylib", "missing-gpu"];
        cmd.extend_from_slice(args);
        let err = self.check(&cmd, code);
        if code == 1 {
            assert!(err.contains("missing-gpu"), "{err}");
        }
        err
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn q35_platform_and_io_validation() {
    let r = Rig::new();
    r.write("rom", [0x55, 0xaa]);
    r.write("empty", []);
    File::create(r.0.join("large"))
        .unwrap()
        .set_len((16 << 20) + 1)
        .unwrap();
    r.write("profile", r#"{"schema":1,"id":"whp-test"}"#);
    r.write("bad", r#"{"schema":1,"id":"bad","unknown":0}"#);
    for model in [
        "macos",
        "darwin",
        "skylake",
        "macpro7_1",
        "imacpro1_1",
        "imac19_1",
        "macbookpro16_1",
    ] {
        r.parse_run(
            &[
                "--apple-profile",
                model,
                "--gpu-rom",
                "rom",
                "--gpu-pool-mib",
                "512",
                "--applesmc-osk",
                &"x".repeat(64),
                "--backing-root",
                ".",
                "--display",
                "1024x768",
                "--screenshot-out",
                "frame.png",
                "--bootorder",
                "/pci@i0cf8/scsi@6\n",
                "--profile",
                "profile",
                "--port-forward",
                "0:22",
                "--control",
                "stdio",
            ],
            1,
        );
    }
    for (flag, val) in [
        ("--apple-profile", "unknown"),
        ("--gpu-rom", "missing"),
        ("--gpu-rom", "empty"),
        ("--gpu-rom", "large"),
        ("--gpu-rom", "."),
        ("--pool-mib", "0"),
        ("--pool-mib", "3"),
        ("--gpu-pool-mib", "65538"),
        ("--bootorder", ""),
        ("--profile", "bad"),
        ("--profile", "missing"),
        ("--display", "0x480"),
        ("--display", "70000x768"),
        ("--port-forward", "0:0"),
        ("--port-forward", "0.0.0.0:5:5"),
        ("--exit-hotkey", "Ctrl+Ctrl+F"),
        ("--backing-root", "rom"),
        ("--backing-root", "missing"),
        ("--screenshot-out", "rom"),
    ] {
        r.parse_run(&[flag, val], 2);
    }
    for key in ["x".repeat(63), "x".repeat(65), "é".repeat(32)] {
        let err = r.parse_run(&["--applesmc-osk", &key], 2);
        assert!(!err.contains(&key));
    }
    r.parse_run(&["--nvme-opencore", "oc"], 1);
    for slot in ["--virtio-blk", "--nvme"] {
        r.parse_run(&[slot, "same", "--nvme-opencore", "same"], 2);
        r.parse_run(&[slot, "same,ro", "--nvme-opencore", "same,ro"], 1);
    }
    r.parse_run(&["--gpu-pool-mib", "4", "--pool-mib", "4"], 2);
    r.parse_run(&["--net-mode", "switch:test", "--port-forward", "0:22"], 2);
    r.parse_run(
        &["--screenshot-out", "dup", "--save-state-on-exit", "dup"],
        2,
    );
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("rom", r.0.join("link")).unwrap();
        r.parse_run(&["--gpu-rom", "link"], 2);
    }
}

#[test]
fn plugin_schema_is_optional_and_strict_on_both_architectures() {
    let r = Rig::new();
    let mut spec = json!({
        "executable":BIN,"artifact_sha256":"0".repeat(64),"address":"wave-i-worker",
        "handshake":{"abi_major":1,"abi_minor":0,"kind":"vsock","plugin_id":"echo",
            "plugin_version":"1","features":5,"queue_count":1,"ring_depth":16,
            "arena_bytes":2097152,"worker_pid":0}
    });
    for (schema, code) in [
        (None, 1),
        (Some(json!(1)), 1),
        (Some(json!(99)), 2),
        (Some(Value::Null), 2),
    ] {
        if let Some(schema) = schema {
            spec["schema"] = schema;
        }
        r.write("plugin", spec.to_string());
        r.parse_run(&["--plugin-spec", "plugin"], code);
        let err = r.check(
            &["arm64", "--image", "missing", "--plugin-spec", "plugin"],
            code,
        );
        assert_eq!(err.contains("--plugin-spec"), code == 2, "{err}");
    }
}

#[test]
fn vmapple_firmware_and_flat_kernel_read_virtio_mac_via_ecam() {
    let r = Rig::new();
    // Read byte 5 of the guest-visible VirtIO net MAC via PCI_CFG (slot 3)
    // and print it through vmapple PL011 before spinning.
    let words = [
        0x52a00001u32 | (0x2001 << 5), // mov w1, #0x20010000
        0x52a00003 | (0x4001 << 5),
        0x72800003 | (0x8000 << 5), // w3 = 0x40018000
        0x52800004 | (0x3005 << 5),
        0xb9000000 | (0x27 << 10) | (3 << 5) | 4,
        0x52800024,
        0xb9000000 | (0x28 << 10) | (3 << 5) | 4,
        0x39400000 | (0xa4 << 10) | (3 << 5) | 2,
        0x39000022,
        0x14000000,
    ];
    r.write(
        "probe",
        words
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>(),
    );
    for (source, engine) in [("--firmware", "interp"), ("--kernel", "jit")] {
        r.check(
            &[
                "run",
                "--arch",
                "arm64",
                "--machine-profile",
                "vmapple",
                source,
                "probe",
                "--memory-mib",
                "16",
                "--engine",
                engine,
                "--budget",
                "1024",
                "--net-mac",
                "02:ab:cd:00:11:51",
                "--net-nat",
                "--expect",
                "Q",
            ],
            0,
        );
    }
    for mac in [
        "00:00:00:00:00:00",
        "01:00:00:00:00:01",
        "02:zz:00:01:02:03",
        "02:00:00:00:00",
    ] {
        r.check(&["arm64", "--kernel", "probe", "--net-mac", mac], 2);
    }
    r.check(&["arm64", "--firmware", "probe"], 2);
    r.write("empty", []);
    File::create(r.0.join("oversize"))
        .unwrap()
        .set_len((1 << 20) + 1)
        .unwrap();
    for file in ["empty", "oversize", "missing", "."] {
        r.check(
            &["arm64", "--machine-profile", "vmapple", "--firmware", file],
            2,
        );
    }
    r.check(
        &["arm64", "--image", "probe", "--machine-profile", "bad"],
        2,
    );
    r.check(
        &[
            "arm64",
            "--machine-profile",
            "vmapple",
            "--firmware",
            "probe",
            "--image",
            "probe",
        ],
        2,
    );
}

#[cfg(windows)]
mod whp {
    use super::*;
    use fyrun_host::{IpcAddress, IpcStream};
    use std::{
        io::{BufRead, BufReader, Write},
        time::Instant,
    };

    fn rom(r: &Rig) {
        let mut fw = vec![0xff; 4096];
        // Emit '*' on COM1 and spin without acknowledging ACPI events.
        fw[4080..4089].copy_from_slice(&[0xba, 0xf8, 3, 0xb0, b'*', 0xee, 0xfa, 0xeb, 0xfe]);
        r.write("fw", fw);
    }

    #[test]
    fn apple_run_stdio_forwards_and_profile() {
        let r = Rig::new();
        rom(&r);
        r.write("profile", r#"{"schema":1,"id":"wave-i"}"#);
        r.write(
            "in",
            concat!(
                "{\"id\":1,\"method\":\"info\"}\n",
                "{\"id\":2,\"method\":\"shutdown\",\"params\":{\"mode\":\"force\"}}\n"
            ),
        );
        let child = r.spawn(
            &[
                "run",
                "--firmware-code",
                "fw",
                "--memory-mib",
                "32",
                "--apple-profile",
                "darwin",
                "--applesmc-osk",
                &"a".repeat(64),
                "--bootorder",
                "/pci@i0cf8/scsi@6\n",
                "--pool-mib",
                "2",
                "--profile",
                "profile",
                "--port-forward",
                "0:22",
                "--port-forward",
                "127.0.0.1:0:80",
                "--control",
                "stdio",
                "--timeout-secs",
                "8",
            ],
            File::open(r.0.join("in")).unwrap().into(),
        );
        assert!(r.finish(child, 0).contains("wave-i"));
        let lines: Vec<Value> = fs::read_to_string(r.0.join("out"))
            .unwrap()
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        assert_eq!(lines[0]["event"], "ready");
        assert_eq!(lines[0]["forwards"][1]["guest"], 80);
        assert_ne!(lines[0]["forwards"][0]["host"], "127.0.0.1:0");
        assert_eq!(lines[2]["result"]["mode"], "force");
    }

    fn rpc(stream: &mut BufReader<IpcStream>, method: &str, params: Value) -> Value {
        writeln!(
            stream.get_mut(),
            "{}",
            json!({"id":1,"method":method,"params":params})
        )
        .unwrap();
        loop {
            let mut line = String::new();
            assert_ne!(stream.read_line(&mut line).unwrap(), 0);
            let reply: Value = serde_json::from_str(&line).unwrap();
            if reply["id"] == 1 {
                assert!(reply.get("error").is_none(), "{reply}");
                return reply["result"].clone();
            }
        }
    }

    #[test]
    fn boot_snapshot_window_and_acpi_are_live() {
        let r = Rig::new();
        rom(&r);
        for (flag, bad) in [
            ("--exit-hotkey", "F"),
            ("--prefault-limit-mib", "0"),
            ("--prefault-limit-mib", "65537"),
        ] {
            r.check(&["boot", "--kernel", "missing", flag, bad], 2);
        }
        let base = [
            "boot",
            "--firmware-code",
            "fw",
            "--memory-mib",
            "32",
            "--gpu-backend",
            "2d",
            "--non-interactive",
            "--quiet-serial",
            "--timeout-secs",
            "15",
        ];
        let mut save = base.to_vec();
        save.extend(["--expect", "*", "--save-state-on-exit", "before"]);
        r.check(&save, 0);
        r.check(&save, 1);
        let mut broken = fs::read(r.0.join("before")).unwrap();
        broken.push(1);
        r.write("broken", broken);
        let mut bad = base.to_vec();
        bad.extend(["--load-state", "broken", "--save-state-on-exit", "never"]);
        r.check(&bad, 1);
        assert!(!r.0.join("never").exists());
        let name = format!(r"\\.\pipe\wave-i-{}", std::process::id());
        let spec = format!("pipe:{name}");
        let mut live = base.to_vec();
        live.extend([
            "--native-fullscreen",
            "--exit-hotkey",
            "Ctrl+Shift+F",
            "--prefault-limit-mib",
            "1",
            "--load-state",
            "before",
            "--save-state-on-exit",
            "after",
            "--control",
            &spec,
        ]);
        let child = r.spawn(&live, Stdio::null());
        let timeout = Duration::from_secs(7);
        let pipe = IpcStream::connect(IpcAddress::NamedPipe(name), timeout)
            .unwrap_or_else(|e| panic!("{e}: {:?}", fs::read_to_string(r.0.join("err"))));
        pipe.set_read_timeout(Some(timeout)).unwrap();
        pipe.set_write_timeout(Some(timeout)).unwrap();
        let mut stream = BufReader::new(pipe);
        for method in ["hello", "info"] {
            let result = rpc(&mut stream, method, json!({}));
            let caps = result["capabilities"].as_array().unwrap();
            for key in [
                "display.window_state",
                "display.first_frame",
                "input.hotkey",
                "vm.load_state",
            ] {
                assert!(caps.contains(&json!(key)), "{result}");
            }
        }
        let start = Instant::now();
        loop {
            let d = rpc(&mut stream, "display.info", json!({}));
            if d["window_created"] == true && d["fullscreen"] == true {
                assert!(d["hwnd"].as_u64().is_some_and(|h| h != 0));
                break;
            }
            assert!(start.elapsed() < timeout, "{d}");
            std::thread::sleep(Duration::from_millis(20));
        }
        for _ in 0..2 {
            assert_eq!(
                rpc(&mut stream, "shutdown", json!({"mode":"acpi"}))["mode"],
                "acpi"
            );
        }
        std::thread::sleep(Duration::from_millis(250));
        assert_eq!(rpc(&mut stream, "status", json!({}))["state"], "running");
        assert_eq!(
            rpc(&mut stream, "shutdown", json!({"mode":"force"}))["mode"],
            "force"
        );
        drop(stream);
        r.finish(child, 0);
        assert!(r.0.join("after").is_file());
    }
}

#[test]
fn backing_root_contains_the_resolved_parent_relative_base() {
    use fyrun_storage::{Qcow2Backend, create_qcow2};
    let r = Rig::new();
    fs::create_dir(r.0.join("overlays")).unwrap();
    r.write("base", vec![0; 1 << 20]);
    r.write("spin", 0x14000000u32.to_le_bytes());
    let path = r.0.join("overlays/disk");
    create_qcow2(&path, 1 << 20, 16, None).unwrap();
    Qcow2Backend::rebase_backing(path, Some("../base"), Some("raw")).unwrap();
    for slot in ["--virtio-blk", "--nvme"] {
        let mut cmd = vec![
            "arm64",
            "--image",
            "spin",
            "--budget",
            "2",
            "--memory-mib",
            "16",
            slot,
            "overlays/disk,ro",
        ];
        assert!(r.check(&cmd, 1).contains("backing"));
        cmd.extend(["--backing-root", "overlays"]);
        assert!(r.check(&cmd, 1).contains("backing"));
        cmd.pop();
        cmd.push(".");
        r.check(&cmd, 0);
    }
}
