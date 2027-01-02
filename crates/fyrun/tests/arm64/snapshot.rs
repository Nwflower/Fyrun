//! Snapshot and serial regression tests for `fyrun arm64`.
use fyrun_machine_arm64::platform::{PL011_BASE, RAM_BASE};
use fyrun_testkit::process::ManagedChild;
use std::fs::{self, File};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::fixture::*;

#[test]
fn vmapple_snapshots_preserve_legacy_and_optional_audio() {
    use fyrun_machine_arm64::platform::{
        Arm64Machine, Arm64MachineBackends, Arm64MachineConfig, snapshot,
    };
    let rig = Rig::new();
    rig.write_bin("loop", &0x14000000u32.to_le_bytes());
    let base =
        "arm64 --machine-profile vmapple --engine interp --image loop --memory-mib 32 --budget 2";
    for (n, flags) in ["", "--usb-uac", "--virtio-sound --microphone"]
        .iter()
        .enumerate()
    {
        let save = format!("new{n}.snap");
        rig.run_line(&format!("{base} {flags} --save-state-on-exit {save}"), 0);
        assert!(!snapshot::requires_legacy_sound(&rig.0.join(&save)).unwrap());
        rig.run_line(&format!("{base} {flags} --load-state {save}"), 0);
    }
    for (n, flags) in ["", "--usb-uac"].iter().enumerate() {
        let machine = Arm64Machine::new_with_backends(
            Arm64MachineConfig::vmapple(32 << 20),
            Arm64MachineBackends {
                legacy_sound: true,
                usb_audio: (n == 1).then(|| {
                    fyrun_devices::usb::UsbAudioDevice::new(
                        fyrun_devices::usb::AudioClass::Uac2,
                        None,
                        None,
                    )
                    .unwrap()
                }),
                ..Default::default()
            },
        )
        .unwrap();
        let mut cpu = machine.initial_cpu_state();
        cpu.pc = machine.config().platform.ram_base.0 + 0x1000;
        use fyrun_types::{Gpa, GuestMemory};
        machine
            .memory()
            .write_gpa(Gpa(cpu.pc), &0x14000000u32.to_le_bytes())
            .unwrap();
        snapshot::save_snapshot(&machine, &[cpu], &rig.0.join(format!("old{n}.snap"))).unwrap();
        rig.run_line(
            &format!(
                "{base} {flags} --pauth null --load-state old{n}.snap --save-state-on-exit resaved{n}.snap"
            ),
            0,
        );
        assert!(snapshot::requires_legacy_sound(&rig.0.join(format!("resaved{n}.snap"))).unwrap());
    }
}

#[test]
fn screenshot_requires_a_new_distinct_target_and_active_scanout() {
    let rig = Rig::new();
    rig.write_bin("nop", &0xd503201fu32.to_le_bytes());
    let args = "arm64 --image nop --memory-mib 16 --budget 1 --screenshot-out frame.png";
    for flag in [
        "--dtb-out",
        "--serial-log",
        "--telemetry-log",
        "--save-state-on-exit",
        "--load-state",
        "--xnu-boot --boot-fb-ppm",
    ] {
        let (_, err) = rig.run_line(&format!("{args} {flag} frame.png"), 2);
        assert!(
            err.contains("--screenshot-out") && err.contains("distinct"),
            "{err}"
        );
    }
    let (_, err) = rig.run_line(&format!("{args} --save-state-on-exit vm.snap"), 1);
    assert!(rig.0.join("vm.snap").is_file());
    assert!(
        err.contains("--screenshot-out: inactive scanout 0"),
        "{err}"
    );
    assert!(!rig.0.join("frame.png").exists() && rig.has_no_partials());
    rig.write_bin("frame.png", b"original");
    assert!(rig.run_line(args, 2).1.contains("new screenshot"));
    assert_eq!(fs::read(rig.0.join("frame.png")).unwrap(), b"original");
}

#[test]
fn screenshot_publishes_the_restored_scanout_as_png() {
    use fyrun_devices::virtio::{NOTIFY, gpu_proto::*};
    use fyrun_machine_arm64::platform::{
        Arm64Machine, Arm64MachineConfig, snapshot::save_snapshot,
    };
    use fyrun_types::{BusAccessResult::Handled, Gpa, GuestMemory, MmioHandler};
    let rig = Rig::new();
    let machine = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 16 << 20)).unwrap();
    let gpu = &machine.devices().virtio_gpu;
    let write = |offset, width, value: u64| {
        assert_eq!(
            gpu.mmio_write(offset, &value.to_le_bytes()[..width]),
            Handled
        );
    };
    let put = |addr, data: &[u8]| machine.memory().write_gpa(Gpa(addr), data).unwrap();
    let nop = 0xd503201fu32.to_le_bytes();
    rig.write_bin("nop", &nop);
    put(ENTRY_PA, &nop);
    // Negotiate VERSION_1 and set up the GPU control queue in guest RAM.
    let desc = RAM_BASE + 0x10000;
    let avail = desc + 0x400;
    let used = desc + 0x800;
    gpu.config_write(4, 2, 6).unwrap();
    for (offset, width, value) in [
        (20, 1, 1),
        (20, 1, 3),
        (8, 4, 1),
        (12, 4, 1),
        (20, 1, 11),
        (22, 2, 0),
        (24, 2, 8),
        (32, 8, desc),
        (40, 8, avail),
        (48, 8, used),
        (28, 2, 1),
        (20, 1, 15),
    ] {
        write(offset, width, value);
    }
    // Publish a 2x1 surface using a request and response descriptor per command.
    let commands = [
        (RESOURCE_CREATE_2D, &[1, 2, 2, 1][..]),
        (SET_SCANOUT, &[0, 0, 2, 1, 0, 1]),
        (RESOURCE_FLUSH, &[0, 0, 2, 1, 1, 0]),
    ];
    for (i, (op, body)) in commands.into_iter().enumerate() {
        let request = desc + 0x1000 + i as u64 * 256;
        let data = [op, 0, 0, 0, 0, 0]
            .into_iter()
            .chain(body.iter().copied())
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>();
        put(request, &data);
        let head = 2 * i as u16;
        let mut chain = request.to_le_bytes().to_vec();
        chain.extend((data.len() as u32).to_le_bytes());
        chain.extend(1u16.to_le_bytes());
        chain.extend((head + 1).to_le_bytes());
        chain.extend((request + 128).to_le_bytes());
        chain.extend(128u32.to_le_bytes());
        chain.extend(2u32.to_le_bytes());
        put(desc + u64::from(head) * 16, &chain);
        put(avail + 4 + u64::from(head), &head.to_le_bytes());
    }
    put(avail + 2, &3u16.to_le_bytes());
    write(NOTIFY, 2, 0);
    let start = Instant::now();
    while machine.memory().load_u16_atomic(Gpa(used + 2)).unwrap() != 3 {
        assert!(start.elapsed() < Duration::from_secs(5), "GPU timeout");
        std::thread::yield_now();
    }
    let frame = machine.gpu_display(0).unwrap();
    assert!(frame.active);
    save_snapshot(
        &machine,
        &[machine.initial_cpu_state()],
        &rig.0.join("active.snap"),
    )
    .unwrap();
    rig.run_line("arm64 --image nop --memory-mib 16 --pauth null --load-state active.snap --budget 1 --screenshot-out frame.png", 0);
    let png = fs::read(rig.0.join("frame.png")).unwrap();
    assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert_eq!(png, frame.encode_png().unwrap());
    assert!(rig.has_no_partials());
}

#[test]
fn u51_b01_pl011_over_64k_cross_batch_and_post_restore() {
    let r = Rig::new();
    // Emit 4 * 16384 = 65536 'A' bytes with pacing so the host drains before TX_CAP, then 'Z'.
    let mut over = Asm::default();
    over.mov_imm(10, PL011_BASE);
    over.movz(11, u16::from(b'A'), 0);
    over.movz(12, 4, 0); // outer = 4 chunks
    let outer = over.0.len();
    over.mov_imm(13, 16_384);
    let inner = over.0.len();
    over.strb(11, 10);
    over.sub_imm(13, 13, 1);
    over.cmp_imm(13, 0);
    over.b_ne(inner as i32 - over.0.len() as i32);
    // Pause ~10-20ms in interp/jit so the 1ms monitor thread drains each 16 KiB batch.
    over.delay(14, 150_000);
    over.sub_imm(12, 12, 1);
    over.cmp_imm(12, 0);
    over.b_ne(outer as i32 - over.0.len() as i32);
    over.movz(11, u16::from(b'Z'), 0);
    over.strb(11, 10);
    over.psci(PSCI_SYSTEM_OFF);
    r.write_bin("over64k.bin", &over.bytes());
    for (idx, engine) in engines().iter().enumerate() {
        let log = format!("over-{idx}.log");
        let cmd = format!(
            "arm64 --image over64k.bin --memory-mib 32 --engine {engine} --budget 5000000 --expect AZ --serial-log {log} --quiet-serial"
        );
        let (_, err) = r.run_line(&cmd, 0);
        assert!(err.contains("matched=true"), "{engine}: {err}");
        let got = fs::read(r.0.join(&log)).unwrap();
        assert_eq!(got.len(), 65_537, "{engine}: got {} bytes", got.len());
        assert_eq!(got.last(), Some(&b'Z'));
        assert!(got[..65_536].iter().all(|&b| b == b'A'));
    }

    // Direct post-restore full-capacity (64 KiB) PL011 TX buffer recovery test.
    let cfg = fyrun_machine_arm64::platform::Arm64MachineConfig::new(RAM_BASE, 16 << 20);
    let m1 = fyrun_machine_arm64::platform::Arm64Machine::new(cfg.clone()).unwrap();
    for _ in 0..65_536 {
        fyrun_types::MmioHandler::mmio_write(m1.uart().as_ref(), 0, &b'F'.to_le_bytes());
    }
    assert_eq!(m1.uart().tx_bytes().unwrap().len(), 65_536);
    let snap = m1.save_smp_vmstate(&[m1.initial_cpu_state()]).unwrap();
    let m2 = fyrun_machine_arm64::platform::Arm64Machine::new(cfg).unwrap();
    let _cpus = m2.restore_smp_vmstate(&snap).unwrap();
    assert_eq!(m2.uart().drain_tx().unwrap().len(), 65_536);
    fyrun_types::MmioHandler::mmio_write(m2.uart().as_ref(), 0, &b'Z'.to_le_bytes());
    assert_eq!(m2.uart().drain_tx().unwrap(), b"Z");
    // Also verify CLI restore drains pre-snapshot bytes and emits post-restore output.
    let mut fill_then_snap = Asm::default();
    fill_then_snap.mov_imm(10, PL011_BASE);
    fill_then_snap.movz(11, u16::from(b'F'), 0);
    fill_then_snap.mov_imm(13, 1024);
    let lp2 = fill_then_snap.0.len();
    fill_then_snap.strb(11, 10);
    fill_then_snap.add_imm(14, 14, 0);
    fill_then_snap.sub_imm(13, 13, 1);
    fill_then_snap.cmp_imm(13, 0);
    fill_then_snap.b_ne(lp2 as i32 - fill_then_snap.0.len() as i32);
    fill_then_snap.delay(12, 20_000);
    fill_then_snap.puts(10, 11, "POST-OK\n");
    fill_then_snap.psci(PSCI_SYSTEM_OFF);
    r.write_bin("fill-snap.bin", &fill_then_snap.bytes());
    r.run_line("arm64 --image fill-snap.bin --memory-mib 32 --engine interp --budget 12000 --save-state-on-exit f.snap --quiet-serial", 0);
    r.run_line("arm64 --image fill-snap.bin --memory-mib 32 --engine interp --load-state f.snap --budget 200000 --expect POST-OK --serial-log post.log --quiet-serial", 0);
    assert_eq!(
        fs::read_to_string(r.0.join("post.log")).unwrap(),
        "POST-OK\n"
    );
}

#[test]
fn u51_b02_secondary_reset_and_fatal_exit_win_over_bsp() {
    let r = Rig::new();
    for (name, is_reset) in [("sec-reset.bin", true), ("sec-fatal.bin", false)] {
        let mut img = Asm::default();
        img.cpu_on(1, SEC_PA, 0);
        img.wfi();
        img.b_rel(-1);
        img.pad_to(SEC_OFFSET);
        if is_reset {
            img.psci(PSCI_SYSTEM_RESET);
        } else {
            img.hvc(1);
        }
        img.b_rel(0);
        r.write_bin(name, &img.bytes());
        for engine in engines() {
            let cmd = format!(
                "arm64 --image {name} --cpus 2 --memory-mib 32 --engine {engine} --budget 20000000 --timeout-secs 15 --quiet-serial"
            );
            let expected = if is_reset { 10 } else { 1 };
            let (_, err) = r.run_line(&cmd, expected);
            if !is_reset {
                assert!(err.contains("unhandled HVC"), "{engine}: {err}");
            }
        }
    }
}

#[test]
fn u51_b03_unread_stdout_pipe_respects_timeout() {
    let r = Rig::new();
    let mut flood = Asm::default();
    flood.mov_imm(10, PL011_BASE);
    flood.movz(11, u16::from(b'X'), 0);
    flood.strb(11, 10);
    flood.b_rel(-1);
    r.write_bin("flood.bin", &flood.bytes());
    for engine in engines() {
        let t0 = Instant::now();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_fyrun"));
        cmd.current_dir(&r.0)
            .args(w(&format!(
                "arm64 --image flood.bin --memory-mib 32 --engine {engine} --timeout-secs 1"
            )))
            .stdin(Stdio::null())
            .stdout(Stdio::piped()) // Intentionally never read!
            .stderr(File::create(r.0.join(format!("flood-{engine}.err"))).unwrap());
        let outcome = ManagedChild::spawn(&mut cmd)
            .unwrap()
            .wait_or_terminate(Duration::from_secs(6))
            .unwrap();
        assert!(
            outcome.confirmed_dead_after_drop && !outcome.timed_out,
            "{engine}"
        );
        assert_eq!(outcome.exit_code, Some(0), "{engine}");
        assert!(
            t0.elapsed() < Duration::from_secs(4),
            "{engine}: took {:?}",
            t0.elapsed()
        );
    }
}

#[test]
fn u51_b04_duplicate_writable_disk_aliases_and_hardlinks() {
    let r = Rig::new();
    r.run_line("img create -f qcow2 disk.qcow2 4MiB", 0);
    fs::hard_link(r.0.join("disk.qcow2"), r.0.join("alias.qcow2")).unwrap();
    let mut off = Asm::default();
    off.psci(PSCI_SYSTEM_OFF);
    r.write_bin("off.bin", &off.bytes());
    for bad in [
        "arm64 --image off.bin --memory-mib 32 --nvme disk.qcow2 --virtio-blk ./disk.qcow2",
        "arm64 --image off.bin --memory-mib 32 --nvme disk.qcow2 --virtio-blk alias.qcow2",
        "arm64 --image off.bin --memory-mib 32 --nvme disk.qcow2,ro --virtio-blk alias.qcow2",
    ] {
        let (_, err) = r.run_line(bad, 1);
        assert!(err.contains("same underlying file"), "{bad}: {err}");
    }
    // Dual read-only mount of the same underlying file must succeed.
    r.run_line(
        "arm64 --image off.bin --memory-mib 32 --nvme disk.qcow2,ro --virtio-blk alias.qcow2,ro --quiet-serial",
        0,
    );
}

#[test]
fn u51_b05_inner_and_outer_vmstate_trailing_bytes_rejected() {
    let r = Rig::new();
    let mut off = Asm::default();
    off.psci(PSCI_SYSTEM_OFF);
    r.write_bin("off.bin", &off.bytes());
    r.run_line(
        "arm64 --image off.bin --memory-mib 32 --engine interp --save-state-on-exit good.snap --quiet-serial",
        0,
    );
    let good = fs::read(r.0.join("good.snap")).unwrap();
    // Outer trailing byte.
    let mut outer = good.clone();
    outer.push(0xAA);
    r.write_bin("outer.snap", &outer);
    let (_, err) = r.run_line(
        "arm64 --image off.bin --memory-mib 32 --engine interp --load-state outer.snap --quiet-serial",
        1,
    );
    assert!(err.contains("trailing"), "{err}");
    // Inner VMState trailing byte with updated vmstate_len.
    let vm_len = u64::from_le_bytes(good[28..36].try_into().unwrap()) as usize;
    let mut inner = Vec::with_capacity(good.len() + 1);
    inner.extend_from_slice(&good[..28]);
    inner.extend_from_slice(&((vm_len + 1) as u64).to_le_bytes());
    inner.extend_from_slice(&good[36..36 + vm_len]);
    inner.push(0x55);
    inner.extend_from_slice(&good[36 + vm_len..]);
    r.write_bin("inner.snap", &inner);
    let (_, err) = r.run_line(
        "arm64 --image off.bin --memory-mib 32 --engine interp --load-state inner.snap --quiet-serial",
        1,
    );
    assert!(err.contains("trailing"), "{err}");
}

#[test]
fn cli_aliases_error_precedence_and_jit_snapshot_roundtrip() {
    let r = Rig::new();
    let (_, help) = r.run_line("run --arch=arm64 --help", 0);
    assert!(help.contains("fyrun arm64"), "{help}");
    r.run_line("run --arch=riscv --kernel k", 2);
    r.run_line("run --arch=arm64 --arch x86_64", 2);
    r.run_line("arm64 --image a --load-state s --dtb-out d.dtb", 2);
    fs::create_dir(r.0.join("dir_img")).unwrap();
    r.run_line("arm64 --image dir_img --memory-mib 16", 1);

    // N05: unmet --expect overrides SystemReset (exit 1, not 10).
    let mut reset = Asm::default();
    reset.psci(PSCI_SYSTEM_RESET);
    r.write_bin("reset.bin", &reset.bytes());
    let (_, err) = r.run_line("arm64 --image reset.bin --memory-mib 32 --expect ABSENT", 1);
    assert!(err.contains("absent"), "{err}");

    // JIT 2-vCPU snapshot save/restore.
    let mut smp = Asm::default();
    smp.cpu_on(1, SEC_PA, 0);
    smp.spin_eq(10, 11, FLAG_READY, 1);
    smp.delay(12, 20_000);
    smp.store_u64(FLAG_GO, 1);
    smp.spin_eq(10, 11, FLAG_DONE, 1);
    smp.puts(10, 11, "JIT-SMP-OK\n");
    smp.psci(PSCI_SYSTEM_OFF);
    smp.pad_to(SEC_OFFSET);
    smp.store_u64(FLAG_READY, 1);
    smp.spin_eq(10, 11, FLAG_GO, 1);
    smp.store_u64(FLAG_DONE, 1);
    smp.psci(PSCI_CPU_OFF);
    smp.b_rel(0);
    r.write_bin("jit-smp.bin", &smp.bytes());
    if cfg!(all(
        target_arch = "x86_64",
        any(windows, target_os = "linux")
    )) {
        r.run_line("arm64 --image jit-smp.bin --cpus 2 --memory-mib 32 --engine jit --budget 8000 --save-state-on-exit js.snap --quiet-serial", 0);
        let (_, err) = r.run_line("arm64 --image jit-smp.bin --cpus 2 --memory-mib 32 --engine jit --load-state js.snap --budget 20000000 --timeout-secs 15 --expect JIT-SMP-OK --quiet-serial", 0);
        assert!(err.contains("matched=true"), "{err}");
    }
}
