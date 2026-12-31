//! Error paths must complete before a kernel, hypervisor or worker is opened.
use fyrun_testkit::process::ManagedChild;
use serde_json::json;
use std::{
    fs,
    path::PathBuf,
    process::{Command, Stdio},
    time::Duration,
};
struct Rig(PathBuf);
impl Rig {
    fn new() -> Self {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join(format!(".debug/tmp/q35-vsock-{}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn check(&self, args: &[&str], code: i32, needle: &str) {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_fyrun"));
        // An absent library fails after parsing and before any platform probe.
        cmd.args(["run", "--gpu-dylib", "missing-library"]);
        cmd.args(["--kernel", "missing-kernel"])
            .args(args)
            .current_dir(&self.0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(self.0.join("err")).unwrap());
        let result = ManagedChild::spawn(&mut cmd)
            .unwrap()
            .wait_or_terminate(Duration::from_secs(10))
            .unwrap();
        let err = fs::read_to_string(self.0.join("err")).unwrap();
        assert!(result.confirmed_dead_after_drop && !result.timed_out);
        assert_eq!(result.exit_code, Some(code), "{err}");
        assert!(err.contains(needle), "{err}");
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn vsock_and_worker_validation() {
    let r = Rig::new();
    for cid in ["0", "1", "2", "-1", "18446744073709551616", "foo"] {
        r.check(&["--vsock-cid", cid], 2, "--vsock-cid");
    }
    r.check(&["--vsock-cid", "3", "--vsock-cid", "4"], 2, "duplicate");
    r.check(&["--vsock-socket"], 2, "--vsock-socket");
    r.check(
        &["--vsock-cid", "3", "--vsock-socket", "local.sock"],
        1,
        "missing-library",
    );
    r.check(
        &["--vsock-cid", "18446744073709551615"],
        1,
        "missing-library",
    );
    let spec = ["--plugin-spec", "worker.json"];
    r.check(&spec, 2, "--plugin-spec");
    for bytes in [b"{".to_vec(), b"{}".to_vec(), vec![b' '; 65537]] {
        fs::write(r.0.join("worker.json"), bytes).unwrap();
        r.check(&spec, 2, "--plugin-spec");
    }
    let mut data = json!({
        "executable":std::env::current_exe().unwrap(),
        "artifact_sha256":"0".repeat(64),"address":"q35-worker",
        "handshake":{"abi_major":1,"abi_minor":0,"kind":"vsock","plugin_id":"echo",
            "plugin_version":"1","features":5,"queue_count":1,"ring_depth":16,
            "arena_bytes":2097152,"worker_pid":0}
    });
    let save = |v: &serde_json::Value| fs::write(r.0.join("worker.json"), v.to_string()).unwrap();
    save(&data);
    r.check(&spec, 1, "missing-library");
    r.check(
        &[
            "--plugin-spec",
            "worker.json",
            "--vsock-socket",
            "local.sock",
        ],
        2,
        "conflicts",
    );
    for (key, value) in [
        ("plugin_id", json!("bad/id")),
        ("abi_major", json!(2)),
        ("features", json!(1)),
        ("ring_depth", json!(15)),
        ("worker_pid", json!(1)),
    ] {
        let mut bad = data.clone();
        bad["handshake"][key] = value;
        save(&bad);
        r.check(&spec, 2, "--plugin-spec");
    }
    data["artifact_sha256"] = json!("A".repeat(64));
    save(&data);
    r.check(&spec, 2, "--plugin-spec");
}
