use super::{Rig, fs};

#[test]
fn six_nvme_with_host_readonly_media_boot_on_whp() {
    let r = Rig::new();
    let mut code = [0xff; 4096];
    code[4080..4086].copy_from_slice(&[0xba, 0xf9, 0x0c, 0xb0, 6, 0xee]);
    fs::write(r.0.join("code"), code).unwrap();
    for name in ["system", "oc", "installer", "helper", "provision", "tools"] {
        fs::write(r.0.join(name), [0x5a; 4096]).unwrap();
    }
    // Deny write access for the lifetime of the child. Opening the installer
    // read-write would fail even if no guest write reached the disk.
    use std::os::windows::fs::OpenOptionsExt;
    let _guard = fs::File::options()
        .read(true)
        .share_mode(1)
        .open(r.0.join("installer"))
        .unwrap();
    r.check(
        &[
            "run",
            "--firmware-code",
            "code",
            "--memory-mib",
            "32",
            "--timeout-secs",
            "3",
            "--nvme",
            "system",
            "--nvme-opencore",
            "oc",
            "--nvme-extra",
            "installer,ro",
            "--nvme-extra",
            "helper,ro",
            "--nvme-extra",
            "provision",
            "--nvme-extra",
            "tools,ro",
            "--xhci",
            "--virtio-net",
            "--net-mac",
            "02:0a:00:00:00:01",
            "--virtio-sound",
            "--vsock-cid",
            "3",
        ],
        10,
    );
}

#[test]
fn guest_writes_vars_before_shutdown_and_reboot() {
    let r = Rig::new();
    let path = r.0.join("vars");
    fs::write(&path, [0xff; 4096]).unwrap();
    let base = [
        "run",
        "--firmware-code",
        "code",
        "--firmware-vars",
        "vars",
        "--memory-mib",
        "32",
        "--timeout-secs",
        "3",
    ];
    for (offset, exit, readonly) in [(0, 10, false), (1, 0, false), (2, 10, true)] {
        let mut code = [0xff; 4096];
        // At reset CS.base = ffff0000. Write a marker at CS:e000 + offset
        // (the page immediately below CODE), then reset via CF9 or enter S5.
        code[4080..4086].copy_from_slice(&[0x2e, 0xc6, 0x06, offset, 0xe0, 0x42]);
        if exit == 10 {
            code[4086..4092].copy_from_slice(&[0xba, 0xf9, 0x0c, 0xb0, 6, 0xee]);
        } else {
            code[4086..4093].copy_from_slice(&[0xba, 4, 6, 0xb8, 0, 0x20, 0xef]);
        }
        fs::write(r.0.join("code"), code).unwrap();
        let mut args = base.to_vec();
        if readonly {
            args.push("--firmware-vars-readonly");
        }
        r.check(&args, exit);
        let saved = fs::read(&path).unwrap();
        assert_eq!(saved.len(), 4096);
        assert_eq!(saved[0], 0x42);
        assert_eq!(saved[1], if offset == 0 { 0xff } else { 0x42 });
        assert_eq!(saved[2], 0xff);
        assert_eq!(fs::read(r.0.join("code")).unwrap(), code);
    }
    fs::hard_link(&path, r.0.join("alias")).unwrap();
    let mut args = base.to_vec();
    args.extend(["--nvme-extra", "alias,ro"]);
    assert!(r.check(&args, 1).contains("distinct from attached disks"));
}
