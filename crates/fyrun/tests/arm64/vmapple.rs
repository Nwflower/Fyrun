//! ARM64 diagnostic exits and guest-observed vmapple boot inputs.
use fyrun_machine_arm64::platform::RAM_BASE;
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
        static ID: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "k1-{}-{}",
            std::process::id(),
            ID.fetch_add(1, Ordering::Relaxed)
        );
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .unwrap()
            .join(".debug/tmp")
            .join(name);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn write(&self, name: &str, data: impl AsRef<[u8]>) {
        fs::write(self.0.join(name), data).unwrap();
    }

    fn image(&self, words: &[u32]) {
        self.write(
            "probe",
            words
                .iter()
                .flat_map(|w| w.to_le_bytes())
                .collect::<Vec<_>>(),
        );
    }

    fn run(&self, args: &[&str], code: i32) -> String {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_fyrun"));
        cmd.current_dir(&self.0)
            .args(["arm64", "--memory-mib", "16", "--engine", "interp"])
            .args(args)
            .stdin(Stdio::null())
            .stdout(File::create(self.0.join("out")).unwrap())
            .stderr(File::create(self.0.join("err")).unwrap());
        let end = ManagedChild::spawn(&mut cmd)
            .unwrap()
            .wait_or_terminate(Duration::from_secs(30))
            .unwrap();
        let err = fs::read_to_string(self.0.join("err")).unwrap();
        assert!(end.confirmed_dead_after_drop && !end.timed_out, "{err}");
        assert_eq!(end.exit_code, Some(code), "{args:?}: {err}");
        err
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn diagnostic_exits_keep_summary_and_report_architectural_state() {
    fn first_diagnostic(stderr: &str) -> &str {
        let mut lines = stderr.lines();
        assert!(
            lines
                .next()
                .expect("missing ARM64 engine selection line")
                .starts_with("[fyrun] ARM64 requested_engine="),
            "{stderr}"
        );
        if cfg!(feature = "jit-stats") {
            assert!(
                lines
                    .next()
                    .unwrap()
                    .starts_with("[fyrun] jit_stats guest_insns=")
            );
        }
        lines.next().expect("missing ARM64 diagnostic")
    }

    let r = Rig::new();
    let diag = "[fyrun] ARM64 diag vcpu=0 pc=0x100001000 el=1 esr=0x0 far=0x0 vbar=0x0 sctlr=0x0 ttbr0=0x0 elr=0x0";
    let run = |word, code| {
        r.image(&[word]);
        r.run(&["--image", "probe", "--budget", "8"], code)
    };
    let budget = run(0x1400_0000, 0);
    assert_eq!(first_diagnostic(&budget), diag);
    assert!(
        budget.contains("cpus=1 engine=interp Budget PL011=0"),
        "{budget}"
    );
    let sve = run(0x04a0_0000, 1);
    assert_eq!(first_diagnostic(&sve), format!("{diag} insn=0x04a00000"));
    assert!(sve.contains("unimplemented ARM64 insn 0x04a00000"));
    let hvc = run(0xd400_0022, 1);
    assert!(hvc.contains("ARM64 diag vcpu=0") && hvc.contains("unhandled HVC immediate 0x1"));
    r.image(&[0xd400_2461]); // svc #0x123, stop immediately on entry to the vector
    let trap = r.run(&["--image", "probe", "--budget", "1"], 0);
    assert_eq!(
        first_diagnostic(&trap),
        "[fyrun] ARM64 diag vcpu=0 pc=0x200 el=1 esr=0x56000123 far=0x0 vbar=0x0 sctlr=0x0 ttbr0=0x0 elr=0x100001004"
    );
    r.image(&[0x1400_0000]);
    let timeout = r.run(&["--image", "probe", "--timeout-secs", "1"], 0);
    assert!(
        timeout.contains(diag) && timeout.contains("stop=timeout"),
        "{timeout}"
    );
}

fn mov(words: &mut Vec<u32>, reg: u32, value: u64) {
    // MOVZ followed by MOVK for each nonzero higher halfword.
    words.push(0xd280_0000 | ((value as u16 as u32) << 5) | reg);
    for shift in 1..4 {
        let half = (value >> (shift * 16)) as u16;
        if half != 0 {
            words.push(0xf280_0000 | (shift << 21) | (u32::from(half) << 5) | reg);
        }
    }
}

fn emit_bytes(words: &mut Vec<u32>, address: u64, len: u32) {
    mov(words, 2, address);
    for i in 0..len {
        words.push(0x3940_0043 | (i << 10)); // ldrb w3, [x2, #i]
        words.push(0x3900_0023); // strb w3, [x1] (PL011)
    }
}

#[test]
fn firmware_reads_cfg_blob_and_aux_sector_through_bdif() {
    let r = Rig::new();
    const REQUEST: u64 = RAM_BASE + 0x8000;
    const DATA: u64 = RAM_BASE + 0x9000;
    let mut request = Vec::new();
    for (addr, len, flags) in [
        (REQUEST + 48, 16u32, 0u32),
        (DATA, 512, 0x30001),
        (REQUEST + 64, 1, 0),
    ] {
        request.extend(addr.to_le_bytes());
        request.extend(len.to_le_bytes());
        request.extend(flags.to_le_bytes());
    }
    request.extend(0u64.to_le_bytes());
    request.extend(1u64.to_le_bytes()); // sector 1
    request.push(0xff); // must change to success
    r.write("request", request);
    r.write("cfg@blob", b"@CPIO!");
    let mut aux = [0; 1024];
    aux[512..520].copy_from_slice(b"AUX-DATA");
    r.write("media.raw", aux);
    fs::create_dir(r.0.join("work")).unwrap();
    let overlay = r.0.join("work/overlay");
    fyrun_storage::create_qcow2(&overlay, 1024, 16, None).unwrap();
    fyrun_storage::Qcow2Backend::rebase_backing(&overlay, Some("../media.raw"), Some("raw"))
        .unwrap();
    let mut words = Vec::new();
    mov(&mut words, 1, 0x2001_0000);
    mov(&mut words, 2, 0x3001_0408); // BDIF DEVID_AUX doorbell
    mov(&mut words, 3, REQUEST);
    words.push(0xf900_0043); // str x3, [x2]
    emit_bytes(&mut words, REQUEST + 64, 1);
    emit_bytes(&mut words, DATA, 8);
    emit_bytes(&mut words, 0x0040_0018, 8);
    emit_bytes(&mut words, 0x0040_0500, 7);
    emit_bytes(&mut words, RAM_BASE + 0xa001, 6);
    mov(&mut words, 0, 0x8400_0008); // PSCI SYSTEM_OFF
    words.push(0xd400_0002);
    r.image(&words);
    for (disk, ecid) in [
        ("media.raw,ro", "0x8877665544332211"),
        ("media.raw", "8877665544332211"),
        ("work/overlay,ro", "8877665544332211"),
    ] {
        let err = r.run(
            &[
                "--machine-profile",
                "vmapple",
                "--firmware",
                "probe",
                "--budget",
                "1024",
                "--ecid",
                ecid,
                "--serial",
                "VM ABC",
                "--vmapple-aux",
                disk,
                "--backing-root",
                ".",
                "--load-blob",
                "cfg@blob@0x1_0000_a001",
                "--load-blob",
                "request@0x100008000",
            ],
            0,
        );
        assert!(
            err.contains("SystemOff") && !err.contains("ARM64 diag"),
            "{err}"
        );
        let out = fs::read(r.0.join("out")).unwrap();
        assert_eq!(
            out,
            b"\0AUX-DATA\x11\x22\x33\x44\x55\x66\x77\x88VM ABC\0@CPIO!"
        );
    }
}

#[test]
fn apple_options_validate_profile_identity_and_disk_aliases() {
    let r = Rig::new();
    r.image(&[0x1400_0000]);
    r.write("media.raw", [0; 512]);
    for flag in ["--vmapple-aux", "--ecid", "--serial"] {
        let err = r.run(&["--image", "probe", flag, "a"], 2);
        assert!(err.contains("require --machine-profile vmapple"), "{err}");
    }
    let apple = |extra: &[&str], code| {
        let mut args = vec![
            "--image",
            "probe",
            "--machine-profile",
            "vmapple",
            "--budget",
            "1",
        ];
        args.extend_from_slice(extra);
        r.run(&args, code)
    };
    for ecid in ["", "0x", "+1", "-1", "1g", "10000000000000000"] {
        assert!(apple(&["--ecid", ecid], 2).contains("--ecid"));
    }
    for serial in ["", "中文", "bad\tserial", &"x".repeat(32)] {
        assert!(apple(&["--serial", serial], 2).contains("--serial"));
    }
    apple(&["--serial", &"x".repeat(31)], 0);
    let err = apple(
        &["--vmapple-aux", "media.raw,ro", "--virtio-blk", "media.raw"],
        1,
    );
    assert!(err.contains("same underlying file"));
}

#[test]
fn blobs_reject_bad_addresses_overlaps_and_invalid_files() {
    let r = Rig::new();
    r.image(&[0x1400_0000]);
    r.write("blob", [7; 16]);
    r.write("empty", []);
    File::create(r.0.join("oversized"))
        .unwrap()
        .set_len((16 << 20) + 1)
        .unwrap();
    let reject = |args: &[&str], code| {
        let mut cmd = vec!["--image", "probe", "--budget", "1"];
        cmd.extend_from_slice(args);
        let err = r.run(&cmd, code);
        assert!(err.contains("--load-blob"), "{err}");
    };
    for bad in [
        "blob",
        "@0x100002000",
        "blob@+4295000064",
        "blob@0x",
        "blob@0x1__0000_8000",
        "blob@0x10000000000000000",
    ] {
        reject(&["--load-blob", bad], 2);
    }
    for bad in [
        "blob@0x100000",
        "blob@0x100000fff",
        "blob@0x100100000",
        "blob@0x100fffff8",
        "blob@0xfffffffffffffff8",
        "empty@0x100008000",
        "oversized@0x100000000",
        ".@0x100008000",
    ] {
        reject(&["--load-blob", bad], 1);
    }
    reject(
        &[
            "--load-blob",
            "blob@0x10000800f",
            "--load-blob",
            "blob@0x100008000",
        ],
        1,
    );
    reject(&["--initrd", "blob", "--load-blob", "blob@0x100101000"], 1);
    reject(&["--xnu-boot", "--load-blob", "blob@0x100080000"], 1);
    let mut header = [0u8; 64];
    header[16..24].copy_from_slice(&0x80000u64.to_le_bytes());
    header[56..60].copy_from_slice(b"ARM\x64");
    r.write("probe", header);
    reject(&["--load-blob", "blob@0x100004000"], 1);
}

#[test]
fn xnu_blob_bounds_follow_compact_handoff() {
    let r = Rig::new();
    let mut words = Vec::new();
    mov(&mut words, 1, 0x2001_0000);
    // Emit revision/version, top and tree pointer from the guest's X0.
    for (offset, n) in [(0, 4), (32, 8), (96, 8)] {
        for i in 0..n {
            words.push(0x3940_0003 | ((offset + i) << 10));
            words.push(0x3900_0023);
        }
    }
    emit_bytes(&mut words, RAM_BASE + 0x10_0000, 1);
    mov(&mut words, 0, 0x8400_0008);
    words.push(0xd400_0002);
    r.image(&words);
    r.write("blob", [0x42]);
    for p in ["blob@0x100084000", "blob@0x100088000"] {
        assert!(
            r.run(
                &[
                    "--image",
                    "probe",
                    "--machine-profile",
                    "vmapple",
                    "--xnu-boot",
                    "--budget",
                    "150",
                    "--load-blob",
                    p
                ],
                1
            )
            .contains("overlaps boot data")
        );
    }
    assert!(
        r.run(
            &[
                "--image",
                "probe",
                "--machine-profile",
                "vmapple",
                "--xnu-boot",
                "--budget",
                "150",
                "--trace-pc",
                "0x100080000",
                "--serial-log",
                "serial",
                "--load-blob",
                "blob@0x100100000"
            ],
            0
        )
        .contains("SystemOff PL011=21")
    );
    let bytes = fs::read(r.0.join("serial")).unwrap();
    assert_eq!(fs::read(r.0.join("out")).unwrap(), bytes);
    assert_eq!(&bytes[..4], &0x0002_0003u32.to_le_bytes());
    assert_eq!(&bytes[4..12], &(RAM_BASE + 0x8c000).to_le_bytes());
    assert_eq!(&bytes[12..20], &(RAM_BASE + 0x88000).to_le_bytes());
    assert_eq!(bytes[20], 0x42);
}

#[test]
fn xnu_blob_bounds_exclude_headless_vram() {
    let r = Rig::new();
    r.image(&[0x1400_0000]);
    r.write("blob", [0x42; 16]);
    // At 16 MiB with one CPU, the aligned stack guard and 178 VRAM pages
    // leave BootArgs.physBase + memSize at 0x100d14000.
    let vram = RAM_BASE + 0xd14000;
    let run = |mode: &[&str], start: u64, code| {
        let blob = format!("blob@{start:#x}");
        let mut args = mode.to_vec();
        args.extend_from_slice(&["--budget", "1", "--load-blob", &blob]);
        let err = r.run(&args, code);
        if code == 1 {
            assert!(
                err.contains("--load-blob") && err.contains("outside usable RAM"),
                "{err}"
            );
        } else {
            assert!(err.contains("Budget"), "{err}");
        }
    };
    let apple = [
        "--machine-profile",
        "vmapple",
        "--image",
        "probe",
        "--xnu-boot",
    ];
    run(&apple, vram, 1);
    run(&apple, vram - 15, 1); // Last byte falls in VRAM.
    run(&apple, vram - 16, 0); // Exclusive end equals the ceiling.
    let mut smp = apple.to_vec();
    smp.extend_from_slice(&["--cpus", "2"]);
    run(&smp, vram - 0x10000, 1);
    run(
        &["--machine-profile", "vmapple", "--firmware", "probe"],
        vram,
        0,
    );
    run(&["--image", "probe", "--xnu-boot"], vram, 0);
    run(&["--image", "probe"], vram, 0);
}

#[test]
fn xnu_restore_options_and_blob_exclusion() {
    let r = Rig::new();
    r.image(&[0x1400_0000]);
    r.write("disk", [1; 4096]);
    let mut tc = [0; 46];
    tc[0] = 1;
    tc[20] = 1;
    r.write("tc", tc);
    for flag in ["--xnu-ramdisk", "--xnu-trustcache"] {
        assert!(
            r.run(&["--kernel", "probe", flag, "disk"], 2)
                .contains("require --xnu-boot")
        );
    }
    assert!(
        r.run(
            &[
                "--kernel",
                "probe",
                "--xnu-boot",
                "--xnu-ramdisk",
                "disk",
                "--initrd",
                "disk"
            ],
            2
        )
        .contains("conflicts with --initrd")
    );
    let base = [
        "--machine-profile",
        "vmapple",
        "--kernel",
        "probe",
        "--xnu-boot",
        "--budget",
        "1",
        "--xnu-ramdisk",
        "disk",
        "--xnu-trustcache",
        "tc",
        "--xnu-trustcache",
        "tc",
    ];
    r.run(&base, 0);
    for addr in ["tc@0x10007c000", "tc@0x10008c000", "tc@0x10008fff0"] {
        let mut args = base.to_vec();
        args.extend(["--load-blob", addr]);
        assert!(r.run(&args, 1).contains("overlaps boot data"));
    }
    for path in ["missing", "oversize"] {
        if path == "oversize" {
            File::create(r.0.join(path))
                .unwrap()
                .set_len(17 << 20)
                .unwrap();
        }
        assert!(
            r.run(
                &["--kernel", "probe", "--xnu-boot", "--xnu-ramdisk", path],
                1
            )
            .contains("--xnu-ramdisk")
        );
    }
}

#[test]
fn el0_trace_is_opt_in_bounded_and_reported_on_failure() {
    let r = Rig::new();
    for bad in ["", "2", "0X", "1,,2", "xyz", &["0"; 33].join(",")] {
        assert!(r.run(&["--trace-pc", bad], 2).contains("--trace-pc"));
    }
    for bad in ["0", "9999", "no", "-1"] {
        assert!(
            r.run(&["--trace-el0-svc", bad], 2)
                .contains("--trace-el0-svc")
        );
    }
    assert!(
        r.run(&["--trace-el0-svc"], 2)
            .contains("missing value for --trace-el0-svc")
    );
    r.image(&[0x1400_0000]);
    let base = ["--image", "probe", "--budget", "1"];
    assert!(!r.run(&base, 0).contains("EL0 trace"));
    let args = [base.as_slice(), &["--trace-el0-svc", "16"]].concat();
    let summary = "[fyrun] EL0 trace svc_total=0 eret_el0_total=0 el0_sync_total=0 wfi_total=0 irq_total=0 fiq_total=0";
    let watch = ["--trace-pc", "100001000,0X4", "--trace-pc", "0x100001000"];
    let err = r.run(&[base.as_slice(), &watch].concat(), 0);
    assert!(err.contains(summary));
    assert_eq!(err.matches("PC watch").count(), 2);
    assert!(err.contains("PC watch pc=0x100001000 hits=1"));
    assert!(r.run(&args, 0).contains(summary));
    r.image(&[0x04a0_0000]);
    assert!(r.run(&args, 1).contains(summary));
}
