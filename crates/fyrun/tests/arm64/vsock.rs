//! CLI validation and executable Linux Image handover probes.
use fyrun_testkit::process::ManagedChild;
use serde_json::json;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

const BIN: &str = env!("CARGO_BIN_EXE_fyrun");

struct Rig(PathBuf);
impl Rig {
    fn new(name: &str) -> Self {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join(format!(".debug/tmp/vsock-{}-{name}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let rig = Self(dir);
        let mut image = vec![0; 64];
        image[0..4].copy_from_slice(&0x14000010u32.to_le_bytes()); // B +64
        image[8..16].copy_from_slice(&0x80000u64.to_le_bytes());
        image[16..24].copy_from_slice(&0x200001u64.to_le_bytes());
        image[56..60].copy_from_slice(b"ARM\x64");
        // PACIASP, AUTIASP, load PL011, print '!', PSCI SYSTEM_OFF.
        for word in [
            0xd503233fu32,
            0xd50323bf,
            0xd2a12000,
            0x52800421,
            0x39000001,
            0x52800100,
            0x72b08000,
            0xd4000002,
        ] {
            image.extend(word.to_le_bytes());
        }
        fs::write(rig.0.join("Image"), image).unwrap();
        rig
    }
    fn run(&self, args: &[&str], code: i32) -> String {
        let child = ManagedChild::spawn(
            Command::new(BIN)
                .current_dir(&self.0)
                .args([
                    "arm64",
                    "--kernel",
                    "Image",
                    "--memory-mib",
                    "16",
                    "--budget",
                    "256",
                ])
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(fs::File::create(self.0.join("err")).unwrap()),
        )
        .unwrap();
        let result = child.wait_or_terminate(Duration::from_secs(90)).unwrap();
        let err = fs::read_to_string(self.0.join("err")).unwrap();
        assert!(
            result.confirmed_dead_after_drop && !result.timed_out,
            "{err}"
        );
        assert_eq!(result.exit_code, Some(code), "{err}");
        err
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        if let Err(e) = fs::remove_dir_all(&self.0) {
            eprintln!("cleanup: {e}");
        }
    }
}

#[test]
fn reserved_guest_ids_and_bad_image_addresses() {
    let rig = Rig::new("cid");
    for value in [
        "0",
        "1",
        "2",
        "bad",
        "18446744073709551615",
        "18446744073709551616",
    ] {
        assert!(rig.run(&["--vsock-cid", value], 2).contains("--vsock-cid"));
    }
    rig.run(&["--load-addr", "0x100001000"], 1);
    rig.run(&["--entry", "0x100001000"], 1);
}

#[test]
fn linux_image_impdef_and_initrd() {
    let rig = Rig::new("linux");
    fs::write(rig.0.join("rd"), b"initrd").unwrap();
    for engine in ["interp", "jit"] {
        let err = rig.run(
            &[
                "--engine",
                engine,
                "--pauth",
                "impdef",
                "--vsock-cid",
                "4294967299",
                "--cmdline",
                "console=ttyAMA0",
                "--initrd",
                "rd",
                "--dtb-out",
                engine,
                "--expect",
                "!",
            ],
            0,
        );
        assert!(err.contains("matched=true"), "{err}");
        let dtb = fs::read(rig.0.join(engine)).unwrap();
        assert!(dtb.windows(16).any(|w| w == b"console=ttyAMA0\0"));
        let start = 0x1_0028_4000u64 + (dtb.len() as u64).next_multiple_of(4096);
        for addr in [start, start + 6] {
            assert!(
                dtb.windows(8).any(|w| w == addr.to_be_bytes()),
                "{addr:x} {}",
                dtb.len()
            );
        }
    }
}

#[test]
fn rejects_manifest_typos_before_launch_and_mismatched_artifact() {
    let rig = Rig::new("plugin");
    let manifest = json!({
        "schema":1, "executable":BIN, "sha256":"0".repeat(64),
        "address":format!("arm64-badhash-{}",std::process::id()),
        "handshake":{"abi_major":1,"abi_minor":0,"kind":"vsock","plugin_id":"echo",
            "plugin_version":"1","features":5,"worker_pid":0,"queue_count":1,
            "ring_depth":16,"arena_bytes":4096}
    });
    let check = |spec: serde_json::Value, code| {
        fs::write(rig.0.join("plugin.json"), spec.to_string()).unwrap();
        rig.run(&["--plugin-spec", "plugin.json"], code)
    };
    assert!(check(manifest.clone(), 1).contains("SHA-256 mismatch"));
    for key in [
        "/extra",
        "/handshake/extra",
        "/handshake/ring_depth",
        "/schema",
    ] {
        let mut bad = manifest.clone();
        if let Some(field) = bad.pointer_mut(key) {
            *field = json!(3);
        } else if key.starts_with("/handshake") {
            bad["handshake"]["extra"] = json!(1);
        } else {
            bad["extra"] = json!(true);
        }
        assert!(check(bad, 2).contains("--plugin-spec"));
    }
}
