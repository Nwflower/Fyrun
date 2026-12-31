//! Exercise the shipped binary, including real WHP and local control IPC.
use fyrun_testkit::process::ManagedChild;
use std::{
    fs::{self, File},
    path::PathBuf,
    process::{Command, Stdio},
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};

struct Rig(PathBuf);
impl Rig {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join(".debug/tmp");
        fs::create_dir_all(&root).unwrap();
        let path = root.join(format!(
            "cli-q35-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn spawn(&self, args: &[&str]) -> ManagedChild {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_fyrun"));
        cmd.current_dir(&self.0)
            .args(args)
            .stdin(Stdio::null())
            .stdout(File::create(self.0.join("out")).unwrap())
            .stderr(File::create(self.0.join("err")).unwrap());
        ManagedChild::spawn(&mut cmd).unwrap()
    }
    fn finish(&self, child: ManagedChild, code: i32) -> String {
        let outcome = child.wait_or_terminate(Duration::from_secs(40)).unwrap();
        let stderr = fs::read_to_string(self.0.join("err")).unwrap();
        assert!(
            outcome.confirmed_dead_after_drop,
            "child {} survived",
            outcome.pid
        );
        assert!(!outcome.timed_out, "timed out: {stderr}");
        assert_eq!(outcome.exit_code, Some(code), "{stderr}");
        stderr
    }
    fn check(&self, args: &[&str], code: i32) -> String {
        self.finish(self.spawn(args), code)
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        if let Err(e) = fs::remove_dir_all(&self.0) {
            eprintln!("remove {:?}: {e}", self.0);
            assert!(std::thread::panicking(), "Q35 fixtures leaked");
        }
    }
}

#[test]
fn run_usage_and_validation() {
    let r = Rig::new();
    for flag in ["--help", "-h"] {
        let help = r.check(&["run", flag], 0);
        for text in [
            "fyrun run",
            "--firmware-code",
            "--kernel",
            "--control",
            "--gpu-dylib",
        ] {
            assert!(help.contains(text), "{help}");
        }
    }
    r.check(&["run"], 2);
    r.check(&["run", "--firmware-code", "fw", "--initrd", "rd"], 2);
    r.check(&["run", "--firmware-code", "fw", "--cmdline", "cmd"], 2);
    for (flag, value) in [
        ("--cpus", "0"),
        ("--cpus", "65"),
        ("--memory-mib", "0"),
        ("--memory-mib", "17592186044416"),
        ("--mmio64-gib", "17179869183"),
        ("--timeout-secs", "0"),
        ("--control", "stdio:invalid"),
        ("--control", "pipe:remote"),
        ("--control", r"pipe:\\.\pipe\"),
        ("--control", "unix:"),
        ("--firmware-code", "code"),
        ("--firmware-vars", "vars"),
        ("--nvme", ",ro"),
        ("--virtio-blk", "disk,rw"),
        ("--expect", ""),
    ] {
        r.check(&["run", "--kernel", "kernel", flag, value], 2);
    }
    r.check(&["run", "--kernel", "k", "--cpus", "1", "--cpus", "2"], 2);
    r.check(&["run", "--kernel", "--xhci"], 2);
    r.check(
        &[
            "run",
            "--kernel",
            "k",
            "--nvme",
            "disk",
            "--virtio-blk",
            "disk,ro",
        ],
        2,
    );
    #[cfg(all(windows, target_arch = "x86_64"))]
    assert!(
        r.check(&["run", "--kernel", "k", "--gpu-dylib", "missing.dll"], 1)
            .contains("--gpu-dylib")
    );
    #[cfg(not(all(windows, target_arch = "x86_64")))]
    r.check(
        &[
            "run",
            "--kernel",
            "k",
            "--cpus",
            "64",
            "--control",
            "unix:local.sock",
        ],
        3,
    );
}

#[cfg(all(windows, target_arch = "x86_64"))]
mod whp {
    use super::*;
    use fyrun_host::{IpcAddress, IpcStream};
    use serde_json::{Value, json};
    use std::io::{BufRead, BufReader, Write};

    struct Client(BufReader<IpcStream>);
    impl Client {
        fn connect(r: &Rig, pipe: &str, pid: u32) -> Self {
            let timeout = Duration::from_secs(8);
            let s = IpcStream::connect(IpcAddress::NamedPipe(pipe.into()), timeout).unwrap_or_else(
                |e| panic!("connect: {e}, {:?}", fs::read_to_string(r.0.join("err"))),
            );
            s.set_read_timeout(Some(timeout)).unwrap();
            s.set_write_timeout(Some(timeout)).unwrap();
            let mut client = Self(BufReader::new(s));
            let event = client.line();
            assert_eq!(event["event"], "ready");
            assert_eq!(event["protocol"], 1);
            assert_eq!(event["pid"], pid);
            client
        }
        fn line(&mut self) -> Value {
            let mut line = String::new();
            assert_ne!(self.0.read_line(&mut line).unwrap(), 0);
            serde_json::from_str(&line).unwrap()
        }
        fn rpc(&mut self, method: &str) -> Value {
            let mut request = json!({"id":42, "method":method});
            if method == "shutdown" {
                request["params"] = json!({"mode":"force"});
            } else if method == "serial.write" {
                request["params"] = json!({"data":"ver\r"});
            }
            writeln!(self.0.get_mut(), "{request}").unwrap();
            let response = self.line();
            eprintln!("RPC {method} {response}");
            assert_eq!(response["id"], 42);
            assert!(response.get("error").is_none());
            response["result"].clone()
        }
    }

    fn ovmf_pair() -> Option<(PathBuf, PathBuf)> {
        let (code, vars) = if let (Some(c), Some(v)) = (
            std::env::var_os("FYRUN_OVMF_CODE"),
            std::env::var_os("FYRUN_OVMF_VARS"),
        ) {
            (PathBuf::from(c), PathBuf::from(v))
        } else if let Some(dir) = std::env::var_os("FYRUN_OVMF_DIR") {
            let d = PathBuf::from(dir);
            (d.join("OVMF_CODE_4M.fd"), d.join("OVMF_VARS_4M.fd"))
        } else {
            eprintln!("SKIP OVMF test: set FYRUN_OVMF_CODE/FYRUN_OVMF_VARS or FYRUN_OVMF_DIR");
            return None;
        };
        if !code.is_file() || !vars.is_file() {
            eprintln!(
                "SKIP OVMF test: missing {} or {}",
                code.display(),
                vars.display()
            );
            return None;
        }
        Some((code, vars))
    }

    #[test]
    fn live_ovmf_nvme_control_save_and_restore() {
        let Some((code_path, vars_path)) = ovmf_pair() else {
            return;
        };
        let (code, vars) = (
            code_path.to_str().expect("utf8 OVMF code path"),
            vars_path.to_str().expect("utf8 OVMF vars path"),
        );
        let r = Rig::new();
        r.check(&["img", "create", "-f", "qcow2", "system.qcow2", "4MiB"], 0);
        let info = fyrun_storage::inspect_image(r.0.join("system.qcow2")).unwrap();
        assert_eq!(info.virtual_size, 4 << 20);
        assert_eq!(info.format, fyrun_types::DiskFormat::Qcow2V3);
        let pipe = format!(r"\\.\pipe\fyrun-cli-q35-{}", std::process::id());
        let control = format!("pipe:{pipe}");
        let base = [
            "run",
            "--firmware-code",
            code,
            "--firmware-vars",
            vars,
            "--nvme",
            "system.qcow2",
            "--xhci",
            "--virtio-net",
            "--virtio-sound",
            "--control",
            &control,
            "--quiet-serial",
        ];
        let mut args = base.to_vec();
        args.extend([
            "--serial-log",
            "serial.log",
            "--save-state-on-exit",
            "state",
            "--expect",
            "UEFI Interactive Shell",
            "--timeout-secs",
            "15",
        ]);
        let child = r.spawn(&args);
        let mut client = Client::connect(&r, &pipe, child.pid());
        assert_eq!(client.rpc("ping")["pong"], true);
        assert_eq!(client.rpc("info")["protocol"], 1);
        assert_eq!(client.rpc("status")["state"], "running");
        let report = r.finish(child, 0);
        drop(client);
        assert!(report.contains("matched=true"));
        assert!(fs::read(r.0.join("out")).unwrap().is_empty());
        let log = fs::read(r.0.join("serial.log")).unwrap();
        let banner = "UEFI Interactive Shell v2.2";
        assert!(
            String::from_utf8_lossy(&log).contains(banner),
            "{}",
            String::from_utf8_lossy(&log)
        );
        let mut file = File::open(r.0.join("state")).unwrap();
        let h = fyrun_core::vmstate::inspect_header(&mut file).unwrap();
        assert_eq!(h.ram_bytes, 256 << 20);
        assert_eq!(h.vcpu_count, 1);
        eprintln!(
            "{banner} {report}snapshot={} bytes, exit=0 confirmed_dead_after_drop=true",
            file.metadata().unwrap().len()
        );
        drop(file);

        let mut args = base.to_vec();
        args.extend(["--load-state", "state", "--timeout-secs", "5"]);
        let child = r.spawn(&args);
        let mut client = Client::connect(&r, &pipe, child.pid());
        assert_eq!(client.rpc("vm.pause")["ok"], true);
        assert_eq!(client.rpc("status")["state"], "paused");
        assert_eq!(client.rpc("vm.resume")["ok"], true);
        assert_eq!(client.rpc("shutdown")["mode"], "force");
        let report = r.finish(child, 0);
        assert!(report.contains("Shutdown"), "{report}");
        eprintln!("restored {report}exit=0 confirmed_dead_after_drop=true");
        assert!(fs::read_dir(&r.0).unwrap().all(|f| {
            !f.unwrap()
                .path()
                .extension()
                .is_some_and(|s| s == "partial")
        }));
    }

    // A timer tick can wake the live vCPU during save. Check the actual serialized word.
    fn saved_halted(r: &Rig, snap: &str, report: &str) -> bool {
        use fyrun_machine_x86::{Topology, X86GuestProfile};
        let bytes = fs::read(r.0.join(snap)).unwrap();
        let h = fyrun_core::vmstate::inspect_header(&mut bytes.as_slice()).unwrap();
        let t = Topology::new(
            X86GuestProfile::LinuxGpu.blueprint(1).unwrap(),
            h.ram_bytes,
            None,
        )
        .unwrap();
        let ranges = t.plan().ranges.len() + 3; // MMIO64, CODE and VARS
        let spans = fyrun_testkit::x86::q35_snapshot_spans(&bytes, ranges).unwrap();
        let word = |name| {
            let s = spans.iter().find(|s| s.label == name).unwrap();
            u64::from_le_bytes(bytes[s.start..s.end].try_into().unwrap())
        };
        let activity = word("cpu0.run_state");
        assert!(matches!(activity, 0 | 1));
        eprintln!(
            "{snap} cpu0.run_state={activity} RIP={:#x} bytes={} exit=0 confirmed_dead_after_drop=true\n{report}",
            word("cpu0.regs.rip"),
            bytes.len()
        );
        activity == 1
    }

    #[test]
    fn halted_cli_hlt_timeout_restore() {
        let r = Rig::new();
        // CLI / HLT. A spurious resume executes the reset strobe and exits 10.
        let mut fw = [0xff; 4096];
        fw[4080..4088].copy_from_slice(&[0xfa, 0xf4, 0xba, 0xf9, 0x0c, 0xb0, 6, 0xee]);
        fs::write(r.0.join("fw"), fw).unwrap();
        let mut base = vec!["run", "--firmware-code", "fw"];
        base.extend(["--memory-mib", "32", "--timeout-secs", "1"]);
        let mut args = base.clone();
        args.extend(["--save-state-on-exit", "hlt"]);
        let child = r.spawn(&args);
        let stale = r.0.join(format!(".q35-exit-{}-0.partial", child.pid()));
        File::create_new(&stale)
            .unwrap()
            .write_all(b"stale")
            .unwrap();
        let report = r.finish(child, 0);
        assert_eq!(fs::read(stale).unwrap(), b"stale");
        assert!(saved_halted(&r, "hlt", &report));
        base.extend(["--load-state", "hlt"]);
        base.extend(["--save-state-on-exit", "restored-hlt"]);
        let report = r.check(&base, 0);
        assert!(!report.contains("WHP kept 0x0 instead of 0x2"));
        assert!(saved_halted(&r, "restored-hlt", &report));
    }

    #[test]
    fn halted_ovmf_timeout_restore_answers_com1() {
        let Some((code_path, vars_path)) = ovmf_pair() else {
            return;
        };
        let (code, vars) = (
            code_path.to_str().expect("utf8 OVMF code path"),
            vars_path.to_str().expect("utf8 OVMF vars path"),
        );
        let r = Rig::new();
        let mut base = vec!["run", "--firmware-code", code, "--firmware-vars", vars];
        base.push("--quiet-serial");
        let mut snap = String::new();
        for attempt in 0..5 {
            let next = format!("shell-{attempt}");
            let mut args = base.clone();
            if attempt == 0 {
                args.extend(["--serial-log", "shell.log", "--timeout-secs", "10"]);
            } else {
                args.extend(["--load-state", &snap, "--timeout-secs", "1"]);
            }
            args.extend(["--save-state-on-exit", &next]);
            let report = r.check(&args, 0);
            let log = fs::read(r.0.join("shell.log")).unwrap();
            let log = String::from_utf8_lossy(&log);
            assert!(
                log.contains("UEFI Interactive Shell v2.2") && log.contains("Shell>"),
                "{log}"
            );
            snap = next;
            if saved_halted(&r, &snap, &report) {
                break;
            }
            assert!(attempt < 4, "never captured a halted UEFI shell");
        }
        let pipe = format!(r"\\.\pipe\fyrun-cli-hlt-{}", std::process::id());
        let control = format!("pipe:{pipe}");
        base.extend(["--load-state", &snap, "--control", &control]);
        base.extend([
            "--serial-log",
            "ver.log",
            "--expect",
            "Shell>",
            "--timeout-secs",
            "10",
        ]);
        let child = r.spawn(&base);
        let mut client = Client::connect(&r, &pipe, child.pid());
        assert_eq!(client.rpc("ping")["protocol"], 1);
        assert_eq!(client.rpc("status")["state"], "running");
        assert_eq!(client.rpc("serial.write")["bytes"], 4);
        let report = r.finish(child, 0);
        assert!(!report.contains("WHP kept 0x0 instead of 0x2"));
        let log = fs::read(r.0.join("ver.log")).unwrap();
        let log = String::from_utf8_lossy(&log);
        assert!(
            log.contains("UEFI Interactive Shell v2.2") && log.contains("Shell>"),
            "{log}"
        );
        eprintln!("restored {snap} exit=0 confirmed_dead_after_drop=true\n{report}{log}");
    }

    #[test]
    fn direct_boot_reads_cmdline_and_initrd_and_preserves_snapshots() {
        let r = Rig::new();
        // A Linux protocol 2.12 setup header and a tiny 64-bit entry point.
        let mut image = vec![0u8; 3072];
        image[0x1fe..0x200].copy_from_slice(&[0x55, 0xaa]);
        image[0x201] = 0x66;
        image[0x202..0x206].copy_from_slice(b"HdrS");
        image[0x206..0x208].copy_from_slice(&0x20cu16.to_le_bytes());
        image[0x211] = 1;
        image[0x234] = 1;
        image[0x236] = 1;
        for (offset, value) in [
            (0x22c, 0x37ffffffu32),
            (0x230, 0x200000),
            (0x238, 2048),
            (0x260, 0x100000),
        ] {
            image[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        image.extend([0xba, 0xf8, 0x03, 0, 0]); // mov edx, COM1
        for offset in [0x228u32, 0x218] {
            image.extend([0x8b, 0x9e]); // mov ebx, [rsi + boot_params field]
            image.extend(offset.to_le_bytes());
            image.extend([0x8a, 0x03, 0xee]); // mov al, [rbx] / out dx, al
        }
        image.extend([0xfa, 0xf4, 0xeb, 0xfd]);
        fs::write(r.0.join("kernel"), image).unwrap();
        fs::write(r.0.join("initrd"), b"K").unwrap();
        let base = [
            "run",
            "--kernel",
            "kernel",
            "--cmdline",
            "O",
            "--initrd",
            "initrd",
            "--memory-mib",
            "32",
            "--timeout-secs",
            "3",
            "--expect",
            "OK",
        ];
        let mut save = base.to_vec();
        save.extend(["--save-state-on-exit", "existing"]);
        fs::write(r.0.join("existing"), b"original").unwrap();
        assert!(r.check(&save, 1).contains("new snapshot"));
        assert_eq!(fs::read(r.0.join("existing")).unwrap(), b"original");
        let mut load = base.to_vec();
        load.extend(["--load-state", "existing"]);
        r.check(&load, 1);
        assert!(fs::read(r.0.join("out")).unwrap().is_empty());
        r.check(&base, 0);
        assert_eq!(fs::read(r.0.join("out")).unwrap(), b"OK");
    }

    #[test]
    fn reset_timeout_and_read_only_devices() {
        let r = Rig::new();
        r.check(&["img", "create", "-f", "raw", "disk.raw", "4MiB"], 0);
        r.check(&["img", "create", "blk.qcow2", "4MiB"], 0);
        // Reset vector: mov dx, 0xcf9 / mov al, 6 / out dx, al.
        let mut code = [0xff; 4096];
        code[4080..4086].copy_from_slice(&[0xba, 0xf9, 0x0c, 0xb0, 6, 0xee]);
        fs::write(r.0.join("fw"), code).unwrap();
        r.check(
            &[
                "run",
                "--firmware-code",
                "fw",
                "--nvme",
                "disk.raw,ro",
                "--virtio-blk",
                "blk.qcow2,ro",
                "--memory-mib",
                "32",
                "--cpus",
                "2",
                "--timeout-secs",
                "3",
            ],
            10,
        );
        code[4080..4084].copy_from_slice(&[0xfa, 0xf4, 0xeb, 0xfd]); // cli / hlt / jmp hlt
        fs::write(r.0.join("fw"), code).unwrap();
        let base = [
            "run",
            "--firmware-code",
            "fw",
            "--memory-mib",
            "32",
            "--virtio-blk",
            "disk.raw",
            "--mmio64-gib",
            "4",
            "--timeout-secs",
            "1",
        ];
        let start = std::time::Instant::now();
        r.check(&base, 0);
        assert!(start.elapsed() >= Duration::from_secs(1));
        let mut args = base.to_vec();
        args.extend(["--expect", "absent"]);
        assert!(r.check(&args, 1).contains("absent"));
    }
}
