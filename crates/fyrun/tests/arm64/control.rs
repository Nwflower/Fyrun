//! End-to-end ARM64 v1 RPC over inherited pipes and native local IPC.
use fyrun_host::{IpcAddress, IpcStream};
use fyrun_testkit::process::ManagedChild;
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, BufRead, BufReader, Write},
    path::PathBuf,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(20);
struct Rig(PathBuf);

impl Rig {
    fn new(tag: &str) -> Self {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join(format!(
                ".debug/tmp/arm64-control-{}-{tag}",
                std::process::id()
            ));
        fs::create_dir_all(&dir).unwrap();
        // MOVZ x0, #0x900, LSL 16, print '!', poll FR.RXFE and echo DR.
        let words = [
            0xd2a12000u32,
            0x52800421,
            0x39000001,
            0x39406001,
            0x3727ffe1,
            0x39400001,
            0x39000001,
            0x17fffffc,
        ];
        fs::write(
            dir.join("echo.bin"),
            words
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        Self(dir)
    }
    fn cmd(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_fyrun"));
        cmd.current_dir(&self.0)
            .args([
                "run",
                "--arch",
                "arm64",
                "--image",
                "echo.bin",
                "--cpus",
                "2",
                "--memory-mib",
                "16",
                "--timeout-secs",
                "15",
                "--slice-budget",
                "1024",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(self.0.join("err")).unwrap());
        cmd
    }
    fn finish(&self, child: ManagedChild, code: i32) {
        let outcome = child.wait_or_terminate(TIMEOUT).unwrap();
        let err = fs::read_to_string(self.0.join("err")).unwrap();
        assert!(
            outcome.confirmed_dead_after_drop && !outcome.timed_out,
            "{err}"
        );
        assert_eq!(outcome.exit_code, Some(code), "{err}");
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        if let Err(e) = fs::remove_dir_all(&self.0) {
            eprintln!("cleanup: {e}");
        }
    }
}

fn read(r: &mut impl BufRead) -> Value {
    let mut line = String::new();
    assert_ne!(r.read_line(&mut line).unwrap(), 0, "unexpected RPC EOF");
    serde_json::from_str(&line).unwrap_or_else(|e| panic!("corrupt RPC line {line:?}: {e}"))
}
fn request(w: &mut impl Write, method: &str, params: Value) {
    writeln!(w, "{}", json!({"id":17,"method":method,"params":params})).unwrap();
    w.flush().unwrap();
}
fn reply(r: &mut impl BufRead) -> Value {
    let msg = read(r);
    assert_eq!(msg["id"], 17, "{msg}");
    assert!(msg.get("error").is_none(), "{msg}");
    msg["result"].clone()
}

#[test]
fn vmapple_reports_live_ephemeral_ports_on_ready_and_rpc() {
    use std::net::{Ipv4Addr, SocketAddrV4, TcpStream};
    let rig = Rig::new("forwards");
    fs::write(rig.0.join("echo.bin"), 0x14000000u32.to_le_bytes()).unwrap(); // b .
    let (stdin, mut tx) = io::pipe().unwrap();
    let (rx, stdout) = io::pipe().unwrap();
    let child = ManagedChild::spawn(
        rig.cmd()
            .args([
                "--machine-profile",
                "vmapple",
                "--control",
                "stdio",
                "--engine",
                "interp",
                "--net-mode",
                "nat",
                "--port-forward",
                "127.0.0.1:0:22",
                "--port-forward",
                "0:80",
                "--pool-mib",
                "512",
            ])
            .stdin(stdin)
            .stdout(stdout),
    )
    .unwrap();
    let mut r = BufReader::new(rx);
    let ready = read(&mut r);
    assert_eq!(ready["event"], "ready");
    let forwards = &ready["forwards"];
    assert_eq!(forwards.as_array().unwrap().len(), 2);
    for (i, guest) in [22, 80].into_iter().enumerate() {
        let addr: SocketAddrV4 = forwards[i]["host"].as_str().unwrap().parse().unwrap();
        assert_eq!(*addr.ip(), Ipv4Addr::LOCALHOST);
        assert_ne!(addr.port(), 0);
        assert_eq!(forwards[i]["guest"], guest);
        assert_eq!(forwards[i]["proto"], "tcp");
        TcpStream::connect_timeout(&addr.into(), Duration::from_secs(2)).unwrap();
    }
    for method in ["port_forwards", "forward.list", "status"] {
        request(&mut tx, method, Value::Null);
        assert_eq!(&reply(&mut r)["forwards"], forwards);
    }
    request(&mut tx, "shutdown", Value::Null);
    reply(&mut r);
    rig.finish(child, 0);
}

#[test]
fn stdio_echo_pause_snapshot_resume_and_graceful_shutdown() {
    let rig = Rig::new("stdio");
    let (stdin, mut tx) = io::pipe().unwrap();
    let (rx, stdout) = io::pipe().unwrap();
    let child = ManagedChild::spawn(
        rig.cmd()
            .args([
                "--control",
                "stdio",
                "--serial-log",
                "tx",
                "--display-width",
                "1280",
                "--display-height",
                "720",
                "--engine",
                "interp",
            ])
            .stdin(stdin)
            .stdout(stdout),
    )
    .unwrap();
    let mut r = BufReader::new(rx);
    assert_eq!(read(&mut r)["event"], "ready");
    let mut call = |method: &str, params: Value| {
        request(&mut tx, method, params);
        reply(&mut r)
    };
    assert_eq!(call("hello", Value::Null)["protocol"], 1);
    assert_eq!(call("ping", Value::Null)["pong"], true);
    assert_eq!(call("info", Value::Null)["arch"], "Arm64");
    assert_eq!(call("status", Value::Null)["state"], "running");
    let display = call("display.info", Value::Null);
    assert_eq!(
        (display["width"].as_u64(), display["height"].as_u64()),
        (Some(1280), Some(720))
    );
    call("input.key", json!({"code":30,"pressed":true}));
    call("input.pointer", json!({"x":12,"y":34,"buttons":1}));
    assert_eq!(call("serial.write", json!({"data":"Zed"}))["bytes"], 3);
    let first = call("status", Value::Null)["vm_exits"].as_u64().unwrap();
    let start = Instant::now();
    while call("status", Value::Null)["vm_exits"].as_u64().unwrap() < first + 2 {
        assert!(start.elapsed() < Duration::from_secs(5));
    }
    call("vm.pause", Value::Null);
    assert_eq!(call("status", Value::Null)["state"], "paused");
    let size = call("vm.snapshot.save", json!({"path":"live.snap"}))["bytes"]
        .as_u64()
        .unwrap();
    assert_eq!(size, fs::metadata(rig.0.join("live.snap")).unwrap().len());
    call("vm.resume", Value::Null);
    assert_eq!(call("status", Value::Null)["state"], "running");
    assert_eq!(call("shutdown", Value::Null)["mode"], "acpi");
    assert_eq!(read(&mut r)["reason"], "shutdown");
    rig.finish(child, 0);
    assert_eq!(fs::read(rig.0.join("tx")).unwrap(), b"!Zed");
    let restored = ManagedChild::spawn(rig.cmd().args([
        "--load-state",
        "live.snap",
        "--display-width",
        "1280",
        "--display-height",
        "720",
        "--budget",
        "1024",
        "--quiet-serial",
    ]))
    .unwrap();
    rig.finish(restored, 0);
}

#[test]
fn native_ipc_snapshot_alias_and_force_shutdown() {
    let rig = Rig::new("ipc");
    #[cfg(windows)]
    let addr = IpcAddress::local(&format!("arm64-{}", std::process::id())).unwrap();
    #[cfg(target_os = "linux")]
    let addr = IpcAddress::UnixSocket(
        PathBuf::from("../..")
            .join(
                rig.0
                    .strip_prefix(
                        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                            .parent()
                            .unwrap()
                            .parent()
                            .unwrap(),
                    )
                    .unwrap(),
            )
            .join("control.sock"),
    );
    let spec = match &addr {
        IpcAddress::NamedPipe(name) => format!("pipe:{name}"),
        IpcAddress::UnixSocket(_) => "unix:control.sock".to_owned(),
    };
    let child =
        ManagedChild::spawn(rig.cmd().args(["--control", &spec, "--quiet-serial"])).unwrap();
    let stream = IpcStream::connect(&addr, Duration::from_secs(10)).unwrap();
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    stream.set_write_timeout(Some(TIMEOUT)).unwrap();
    let mut r = BufReader::new(stream);
    assert_eq!(read(&mut r)["event"], "ready");
    let mut call = |method: &str, params: Value| {
        request(r.get_mut(), method, params);
        reply(&mut r)
    };
    assert_eq!(call("info", Value::Null)["arch"], "Arm64");
    call("vm.pause", Value::Null);
    call("snapshot.save", json!({"path":"stop"}));
    assert!(rig.0.join("stop").is_file());
    call("vm.resume", Value::Null);
    assert_eq!(call("shutdown", json!({"mode":"force"}))["mode"], "force");
    rig.finish(child, 0);
}

#[test]
fn stdio_early_stop_alias_and_reboot() {
    let rig = Rig::new("early");
    for (method, code) in [("stop", 0), ("reboot", 10)] {
        fs::write(
            rig.0.join("request"),
            format!("{{\"id\":17,\"method\":\"{method}\"}}\n"),
        )
        .unwrap();
        let child = ManagedChild::spawn(
            rig.cmd()
                .args(["--control", "stdio"])
                .stdin(fs::File::open(rig.0.join("request")).unwrap())
                .stdout(fs::File::create(rig.0.join("out")).unwrap()),
        )
        .unwrap();
        rig.finish(child, code);
        let mut r = BufReader::new(fs::File::open(rig.0.join("out")).unwrap());
        assert_eq!(read(&mut r)["event"], "ready");
        assert_eq!(reply(&mut r)["ok"], true);
        assert_eq!(read(&mut r)["state"], "stopped");
    }
}

#[test]
fn profile_policy_and_device_flags_are_validated() {
    let rig = Rig::new("profile");
    fs::write(rig.0.join("good"),r#"{"schema":1,"id":"test","host_simd_cap":"avx512","jit_code_cache_mib":32,"tlb_entries_per_vcpu":512}"#).unwrap();
    fs::write(
        rig.0.join("bad"),
        r#"{"schema":1,"id":"test","pauth_policy":"null"}"#,
    )
    .unwrap();
    for args in [
        ["--profile", "bad"],
        ["--display-width", "4097"],
        ["--display-height", "0"],
        ["--control", "tcp:1"],
    ] {
        rig.finish(ManagedChild::spawn(rig.cmd().args(args)).unwrap(), 2);
    }
    let child = ManagedChild::spawn(rig.cmd().args([
        "--profile",
        "good",
        "--pauth",
        "full",
        "--net-nat",
        "--quiet-serial",
        "--budget",
        "16",
        "--save-state-on-exit",
        "tuned",
    ]))
    .unwrap();
    rig.finish(child, 0);
    let snap = fs::read(rig.0.join("tuned")).unwrap();
    for key in ["runtime_profile", "FullQarma5"] {
        assert!(snap.windows(key.len()).any(|w| w == key.as_bytes()));
    }
    // Exercise the parsed policy at the VMState boundary independently
    // of which PAuth policies the linked execution engine can execute.
    let mismatch = ManagedChild::spawn(rig.cmd().args([
        "--profile",
        "good",
        "--pauth",
        "impdef",
        "--load-state",
        "tuned",
        "--budget",
        "16",
    ]))
    .unwrap();
    rig.finish(mismatch, 1);
    let error = fs::read_to_string(rig.0.join("err")).unwrap();
    assert!(error.contains("machine=Some(ImpdefFast)"), "{error}");
}
