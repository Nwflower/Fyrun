//! End-to-end tests for `fyrun arm64` and `fyrun run --arch arm64`.
mod monitor;
mod whp;

use fyrun_machine_arm64::platform::{FDT_MAGIC, RAM_BASE, parse_header};
use std::fs;
use std::time::{Duration, Instant};

use super::fixture::*;

fn cstr(buf: &[u8], start: usize) -> &str {
    let end = buf[start..].iter().position(|&b| b == 0).unwrap() + start;
    std::str::from_utf8(&buf[start..end]).unwrap()
}

fn fdt_chosen_props(dtb: &[u8]) -> (Option<String>, Option<u64>, Option<u64>) {
    let hdr = parse_header(dtb).unwrap();
    assert_eq!(hdr.magic, FDT_MAGIC);
    let mut off = hdr.off_dt_struct as usize;
    let end = off + hdr.size_dt_struct as usize;
    let strings = hdr.off_dt_strings as usize;
    let (mut in_chosen, mut depth) = (false, 0usize);
    let (mut bootargs, mut rd_start, mut rd_end) = (None, None, None);
    let u32be = |pos: usize| u32::from_be_bytes(dtb[pos..pos + 4].try_into().unwrap());
    let u64be = |d: &[u8]| {
        (u64::from(u32::from_be_bytes(d[0..4].try_into().unwrap())) << 32)
            | u64::from(u32::from_be_bytes(d[4..8].try_into().unwrap()))
    };
    while off < end {
        let tok = u32be(off);
        off += 4;
        match tok {
            1 => {
                let name = cstr(dtb, off);
                off = (off + name.len() + 4) & !3;
                depth += 1;
                if depth == 2 && name == "chosen" {
                    in_chosen = true;
                }
            }
            2 => {
                if depth == 2 {
                    in_chosen = false;
                }
                depth -= 1;
            }
            3 => {
                let (len, nameoff) = (u32be(off) as usize, u32be(off + 4) as usize);
                off += 8;
                let data = &dtb[off..off + len];
                off = (off + len + 3) & !3;
                if in_chosen {
                    match cstr(dtb, strings + nameoff) {
                        "bootargs" => bootargs = Some(cstr(data, 0).to_owned()),
                        "linux,initrd-start" => rd_start = Some(u64be(data)),
                        "linux,initrd-end" => rd_end = Some(u64be(data)),
                        _ => {}
                    }
                }
            }
            4 => {}
            9 => break,
            other => panic!("unexpected FDT token {other}"),
        }
    }
    (bootargs, rd_start, rd_end)
}

#[test]
fn arm64_usage_and_validation() {
    let r = Rig::new();
    let (_, top_help) = r.run_line("--help", 0);
    assert!(top_help.contains("fyrun arm64"), "{top_help}");
    for line in ["arm64 --help", "run --arch arm64 --help"] {
        let (_, help) = r.run_line(line, 0);
        for needle in [
            "--image",
            "--engine",
            "--pauth",
            "--dtb-out",
            "--port-forward <[127.0.0.1:]h:g>",
            "--window-title <title>",
            "--screenshot-out <path>",
            "--pool-mib <N>",
            "--gpu-pool-mib",
            "--save-state-on-exit",
        ] {
            assert!(help.contains(needle), "{help}");
        }
    }
    for bad in [
        "arm64",
        "run --arch riscv --kernel k",
        "run --arch arm64 --arch x86_64",
        "arm64 --image a --kernel b",
        "arm64 --image a --cpus 0",
        "arm64 --image a --cpus 65",
        "arm64 --image a --memory-mib 0",
        "arm64 --image a --memory-mib 8",
        "arm64 --image a --engine tcg",
        "arm64 --image a --pauth weak",
        "arm64 --image a --load-addr 0x100001001",
        "arm64 --image a --load-addr 0x20000000",
        "arm64 --image a --entry 0x100001002",
        "arm64 --image a --budget 0",
        "arm64 --image a --timeout-secs 0",
        "arm64 --image a --nvme ,ro",
        "arm64 --image a --virtio-blk disk,rw",
        "arm64 --image a --cpus 1 --cpus 2",
        "arm64 --image a --nvme d --virtio-blk d",
        "arm64 --image a --serial-log x --dtb-out x",
    ] {
        r.run_line(bad, 2);
    }
    r.check(&["arm64", "--image", "a", "--expect", ""], 2);
    r.write_bin("payload.bin", &[0x1f, 0x20, 0x03, 0xd5]);
    r.run_line(
        "arm64 --image payload.bin --save-state-on-exit ../escape",
        1,
    );
    r.run_line("arm64 --image payload.bin --dtb-out ../escape.dtb", 1);
    r.write_bin("empty.bin", &[]);
    r.run_line("arm64 --image empty.bin", 1);
    r.write_bin("big.bin", &vec![0u8; 0x11_0000]);
    r.run_line("arm64 --image big.bin", 1);
}

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
#[test]
fn arm64_explicit_engine_is_never_replaced_by_profile() {
    let r = Rig::new();
    let mut a = Asm::default();
    a.psci(PSCI_SYSTEM_OFF);
    r.write_bin("off.bin", &a.bytes());
    r.write_bin(
        "cap.json",
        br#"{"schema":1,"id":"test","host_simd_cap":"sse2"}"#,
    );
    let base = "arm64 --image off.bin --memory-mib 32 --profile cap.json";
    let capped = is_x86_feature_detected!("avx2");
    let (_, log) = r.run_line(&format!("{base} --engine jit"), i32::from(capped));
    if capped {
        assert!(
            log.contains("requested_engine=jit actual_engine=none"),
            "{log}"
        );
        assert!(!log.contains("engine=interp"));
    } else {
        assert!(
            log.contains("requested_engine=jit selected_engine=jit"),
            "{log}"
        );
    }
    let (_, log) = r.run_line(base, 0);
    let expected = if capped { "interp" } else { "jit" };
    assert!(log.contains(&format!("requested_engine=auto selected_engine={expected}")));
}

#[test]
fn arm64_hello_jit_interp_and_dtb_chosen() {
    let r = Rig::new();
    let mut a = Asm::default();
    a.puts(10, 11, "HELLO-ARM64\n");
    a.psci(PSCI_SYSTEM_OFF);
    r.write_bin("hello.bin", &a.bytes());
    let initrd_bytes = b"REIMS-INITRD-PAYLOAD-1234";
    r.write_bin("initrd.bin", initrd_bytes);
    let cmdline = "console=ttyAMA0 earlycon=pl011,0x09000000";
    for (idx, engine) in engines().iter().enumerate() {
        let (log, dtb_name) = (format!("serial-{idx}.log"), format!("vm-{idx}.dtb"));
        let prefix = if idx == 0 {
            "arm64"
        } else {
            "run --arch arm64"
        };
        let pauth = if idx == 0 { "full" } else { "null" };
        let cmd = format!(
            "{prefix} --image hello.bin --initrd initrd.bin --dtb-out {dtb_name} --engine {engine} --pauth {pauth} --memory-mib 32 --expect HELLO-ARM64 --serial-log {log} --quiet-serial"
        );
        let mut args = w(&cmd);
        args.extend(["--cmdline", cmdline]);
        let (stdout, stderr) = r.check(&args, 0);
        assert!(
            stdout.is_empty() && stderr.contains("matched=true"),
            "{stderr}"
        );
        assert_eq!(fs::read_to_string(r.0.join(&log)).unwrap(), "HELLO-ARM64\n");
        let dtb = fs::read(r.0.join(&dtb_name)).unwrap();
        let (bootargs, rd_start, rd_end) = fdt_chosen_props(&dtb);
        assert_eq!(bootargs.as_deref(), Some(cmdline));
        let (start, end) = (rd_start.unwrap(), rd_end.unwrap());
        assert_eq!(end - start, initrd_bytes.len() as u64);
        assert!(start >= RAM_BASE + 0x0010_0000 + dtb.len() as u64 && r.has_no_partials());
    }
}

#[test]
fn arm64_smp_2vcpu_psci_cpu_on_jit_and_interp() {
    let r = Rig::new();
    let mut img = Asm::default();
    img.cpu_on(1, SEC_PA, 0x42);
    img.spin_eq(10, 11, FLAG_READY, 0x42);
    img.puts(10, 11, "BSP-OK\n");
    img.psci(PSCI_SYSTEM_OFF);
    img.pad_to(SEC_OFFSET);
    img.puts(10, 11, "CPU1-OK\n");
    img.mov_imm(10, FLAG_READY);
    img.str64(0, 10);
    img.psci(PSCI_CPU_OFF);
    img.b_rel(0);
    r.write_bin("smp.bin", &img.bytes());
    for (idx, engine) in engines().iter().enumerate() {
        let log_name = format!("smp-{idx}.log");
        let cmd = format!(
            "arm64 --image smp.bin --cpus 2 --memory-mib 32 --engine {engine} --budget 20000000 --timeout-secs 15 --serial-log {log_name}"
        );
        let (stdout, stderr) = r.run_line(&cmd, 0);
        let log = fs::read_to_string(r.0.join(&log_name)).unwrap();
        assert!(
            stderr.contains("cpus=2") && stdout.contains("BSP-OK\n") && log.contains("CPU1-OK\n")
        );
    }
}

#[test]
fn arm64_snapshot_save_restore_1vcpu_and_2vcpu_smp() {
    let r = Rig::new();
    let mut one = Asm::default();
    one.store_u64(FLAG_READY, 0x77);
    one.delay(12, 12_000);
    one.spin_eq(10, 11, FLAG_READY, 0x77);
    one.puts(10, 11, "SNAP1-OK\n");
    one.psci(PSCI_SYSTEM_OFF);
    r.write_bin("snap1.bin", &one.bytes());
    r.run_line("arm64 --image snap1.bin --memory-mib 32 --engine interp --budget 4000 --save-state-on-exit s1.snap --quiet-serial", 0);
    #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
    if is_x86_feature_detected!("avx2") {
        r.write_bin(
            "sse2",
            br#"{"schema":1,"id":"test","host_simd_cap":"sse2"}"#,
        );
        let (_, log) = r.run_line("arm64 --image snap1.bin --memory-mib 32 --engine jit --profile sse2 --load-state s1.snap", 1);
        assert!(
            log.contains("requested_engine=jit actual_engine=none"),
            "{log}"
        );
    }
    let (_, stderr) = r.run_line("arm64 --image snap1.bin --memory-mib 32 --engine interp --load-state s1.snap --budget 200000 --expect SNAP1-OK --serial-log s1.log --quiet-serial", 0);
    assert!(stderr.contains("requested_engine=interp selected_engine=interp"));
    assert!(stderr.contains("restore=true"));
    assert!(stderr.contains("matched=true"));
    assert_eq!(
        fs::read_to_string(r.0.join("s1.log")).unwrap(),
        "SNAP1-OK\n"
    );

    let mut smp = Asm::default();
    smp.cpu_on(1, SEC_PA, 0);
    smp.spin_eq(10, 11, FLAG_READY, 1);
    smp.delay(12, 20_000);
    smp.store_u64(FLAG_GO, 1);
    smp.spin_eq(10, 11, FLAG_DONE, 1);
    smp.puts(10, 11, "SMP-SNAP-OK\n");
    smp.psci(PSCI_SYSTEM_OFF);
    smp.pad_to(SEC_OFFSET);
    smp.store_u64(FLAG_READY, 1);
    smp.spin_eq(10, 11, FLAG_GO, 1);
    smp.puts(10, 11, "SEC-RESUMED\n");
    smp.store_u64(FLAG_DONE, 1);
    smp.psci(PSCI_CPU_OFF);
    smp.b_rel(0);
    r.write_bin("snap2.bin", &smp.bytes());
    r.run_line("arm64 --image snap2.bin --cpus 2 --memory-mib 32 --engine interp --budget 8000 --save-state-on-exit s2.snap --serial-log s2-pre.log --quiet-serial", 0);
    assert!(
        fs::read_to_string(r.0.join("s2-pre.log"))
            .unwrap()
            .is_empty()
    );
    let (_, stderr) = r.run_line("arm64 --image snap2.bin --cpus 2 --memory-mib 32 --engine interp --load-state s2.snap --budget 500000 --expect SMP-SNAP-OK --serial-log s2-post.log --quiet-serial", 0);
    let post = fs::read_to_string(r.0.join("s2-post.log")).unwrap();
    assert!(
        stderr.contains("matched=true")
            && post.contains("SEC-RESUMED\n")
            && post.contains("SMP-SNAP-OK\n")
    );
    assert!(r.has_no_partials());
}

#[test]
fn arm64_disks_timeout_expect_reset_and_snapshot_safety() {
    let r = Rig::new();
    r.run_line("img create -f raw nvme.raw 4MiB", 0);
    r.run_line("img create -f qcow2 blk.qcow2 4MiB", 0);
    let mut spin = Asm::default();
    spin.wfi();
    spin.b_rel(-1);
    r.write_bin("spin.bin", &spin.bytes());
    let t0 = Instant::now();
    r.run_line("arm64 --image spin.bin --memory-mib 32 --nvme nvme.raw,ro --virtio-blk blk.qcow2 --timeout-secs 1 --quiet-serial", 0);
    assert!(t0.elapsed() >= Duration::from_secs(1));
    let (_, stderr) = r.run_line("arm64 --image spin.bin --memory-mib 32 --nvme nvme.raw --virtio-blk blk.qcow2,ro --timeout-secs 1 --expect NEVER --quiet-serial", 1);
    assert!(stderr.contains("absent"), "{stderr}");
    let mut reset = Asm::default();
    reset.psci(PSCI_SYSTEM_RESET);
    r.write_bin("reset.bin", &reset.bytes());
    r.run_line("arm64 --image reset.bin --memory-mib 32", 10);
    r.write_bin("existing.snap", b"original");
    r.run_line(
        "arm64 --image reset.bin --memory-mib 32 --save-state-on-exit existing.snap",
        1,
    );
    assert_eq!(fs::read(r.0.join("existing.snap")).unwrap(), b"original");
    r.run_line(
        "arm64 --image reset.bin --memory-mib 32 --load-state existing.snap",
        1,
    );
}

#[test]
fn arm64_exits_cleanly_when_parent_never_reads_stdout_pipe() {
    use fyrun_machine_arm64::platform::PL011_BASE;
    use fyrun_testkit::process::ManagedChild;
    use std::process::{Command, Stdio};

    const BYTES: u64 = 200_000;
    let r = Rig::new();
    r.run_line("img create -f qcow2 blk.qcow2 4MiB", 0);

    let mut flood = Asm::default();
    flood.mov_imm(10, PL011_BASE);
    flood.movz(11, u16::from(b'X'), 0);
    flood.mov_imm(12, BYTES);
    let loop_idx = flood.0.len();
    flood.strb(11, 10);
    flood.sub_imm(12, 12, 1);
    flood.cmp_imm(12, 0);
    let back = loop_idx as i32 - flood.0.len() as i32;
    flood.b_ne(back);
    flood.psci(PSCI_SYSTEM_OFF);
    r.write_bin("flood.bin", &flood.bytes());

    let base_case = (
        engines()[0],
        vec![
            "arm64".into(),
            "--image".into(),
            "flood.bin".into(),
            "--memory-mib".into(),
            "32".into(),
            "--engine".into(),
            engines()[0].into(),
            "--virtio-blk".into(),
            "blk.qcow2".into(),
            "--serial-log".into(),
            "flood-smp.log".into(),
        ],
    );
    #[cfg(all(windows, target_arch = "x86_64", feature = "rootstock"))]
    let extra_case = std::env::var("FYRUN_TEST_MONITOR_BIN")
        .ok()
        .filter(|mon| !mon.is_empty())
        .map(|mon| {
            (
                "monitor",
                vec![
                    "arm64".into(),
                    "--image".into(),
                    "flood.bin".into(),
                    "--memory-mib".into(),
                    "64".into(),
                    "--engine".into(),
                    "monitor".into(),
                    "--monitor".into(),
                    mon,
                    "--virtio-blk".into(),
                    "blk.qcow2".into(),
                    "--serial-log".into(),
                    "flood-monitor.log".into(),
                ],
            )
        });
    #[cfg(not(all(windows, target_arch = "x86_64", feature = "rootstock")))]
    let extra_case: Option<(&str, Vec<String>)> = None;

    for (tag, args) in std::iter::once(base_case).chain(extra_case) {
        let (unread_stdout, stdout_write) = std::io::pipe().unwrap();
        let err_path = r.0.join(format!("flood-{tag}.err"));
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_fyrun"));
        cmd.current_dir(&r.0)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(stdout_write)
            .stderr(fs::File::create(&err_path).unwrap());
        let child = ManagedChild::spawn(&mut cmd).unwrap();
        drop(cmd);
        // Hold the stdout read end open without reading from it so the OS pipe fills.
        let outcome = child.wait_or_terminate(Duration::from_secs(15)).unwrap();
        drop(unread_stdout);
        let stderr = fs::read_to_string(&err_path).unwrap();
        assert!(
            outcome.confirmed_dead_after_drop && !outcome.timed_out,
            "{tag}: child hung on unread stdout pipe: {stderr}"
        );
        assert_eq!(outcome.exit_code, Some(0), "{tag}: {stderr}");
        let log_name = args.last().unwrap();
        let log_len = fs::metadata(r.0.join(log_name)).unwrap().len();
        assert_eq!(log_len, BYTES, "{tag}: serial log incomplete");
    }
}
