use super::Rig;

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

#[test]
fn extra_media_check_underlying_disk_identity_and_option_errors() {
    let r = Rig::new();
    let path = r.0.join("media");
    std::fs::write(&path, [0x5a; 4096]).unwrap();
    std::fs::hard_link(&path, r.0.join("alias")).unwrap();
    let report = r.check(
        &[
            "run",
            "--kernel",
            "k",
            "--nvme-extra",
            "media,ro",
            "--nvme-extra",
            "alias",
        ],
        1,
    );
    assert!(report.contains("same underlying file"), "{report}");
    for flags in [
        &["--nvme-extra", "disk,rw"][..],
        &["--firmware-vars-readonly"],
        &["--net-mac", "01:00:00:00:00:01"],
        &["--window-title", ""],
    ] {
        let mut args = vec!["run", "--kernel", "k"];
        args.extend_from_slice(flags);
        r.check(&args, 2);
    }
}
