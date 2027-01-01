//! Optional WHP probe with an explicitly trusted library and read-only firmware inputs.
#![cfg(windows)]
use fyrun_testkit::process::ManagedChild;
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

fn workspace_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap()
}

fn gop_scratch_dir() -> PathBuf {
    workspace_root().join(format!(".debug/tmp/gop-{}", std::process::id()))
}

#[test]
fn native_gpu_scratch_dir_stays_inside_workspace_debug() {
    let root = workspace_root();
    assert!(root.join("Cargo.toml").is_file());
    let dir = gop_scratch_dir();
    assert!(dir.starts_with(root.join(".debug/tmp")));
    assert!(!dir.starts_with(Path::new(env!("CARGO_MANIFEST_DIR"))));
}

#[test]
#[ignore = "requires trusted REIMS_TEST_NATIVE_GPU, REIMS_TEST_GOP_ROM, REIMS_TEST_OVMF_CODE and REIMS_TEST_OVMF_VARS"]
fn native_gpu_gop_screenshot_and_final_quiesce() {
    let dir = gop_scratch_dir();
    fs::create_dir_all(&dir).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fyrun"));
    cmd.current_dir(&dir)
        .args([
            "run",
            "--apple-profile",
            "imac19_1",
            "--memory-mib",
            "512",
            "--gpu-pool-mib",
            "512",
            "--display",
            "1024x768",
            "--screenshot-out",
            "screen.png",
            "--timeout-secs",
            "10",
            "--gpu-dylib",
        ])
        .arg(env::var_os("REIMS_TEST_NATIVE_GPU").unwrap())
        .arg("--gpu-rom")
        .arg(env::var_os("REIMS_TEST_GOP_ROM").unwrap())
        .arg("--firmware-code")
        .arg(env::var_os("REIMS_TEST_OVMF_CODE").unwrap())
        .arg("--firmware-vars")
        .arg(env::var_os("REIMS_TEST_OVMF_VARS").unwrap())
        .arg("--firmware-vars-readonly")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(fs::File::create(dir.join("err")).unwrap());
    let end = ManagedChild::spawn(&mut cmd)
        .unwrap()
        .wait_or_terminate(Duration::from_secs(45))
        .unwrap();
    let err = fs::read_to_string(dir.join("err")).unwrap();
    assert!(end.confirmed_dead_after_drop && !end.timed_out, "{err}");
    assert_eq!(end.exit_code, Some(0), "{err}");
    let png = fs::read(dir.join("screen.png")).unwrap();
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    assert_eq!(&png[16..20], &1024u32.to_be_bytes());
    assert_eq!(&png[20..24], &768u32.to_be_bytes());
    fs::remove_dir_all(dir).unwrap();
}
