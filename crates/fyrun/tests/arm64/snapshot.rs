//! Snapshot and serial regression tests for `fyrun arm64`.
use fyrun_machine_arm64::platform::{ENTRY_DEFAULT_OFFSET, PL011_BASE, RAM_BASE};
use fyrun_testkit::process::ManagedChild;
use std::fs::{self, File};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

const ENTRY_PA: u64 = RAM_BASE + ENTRY_DEFAULT_OFFSET;
const SEC_OFFSET: usize = 0x200;
const SEC_PA: u64 = ENTRY_PA + SEC_OFFSET as u64;
const FLAG_READY: u64 = RAM_BASE + 0x2000;
const FLAG_GO: u64 = RAM_BASE + 0x2008;
const FLAG_DONE: u64 = RAM_BASE + 0x2010;
const PSCI_CPU_OFF: u64 = 0x8400_0002;
const PSCI_CPU_ON_64: u64 = 0xC400_0003;
const PSCI_SYSTEM_OFF: u64 = 0x8400_0008;
const PSCI_SYSTEM_RESET: u64 = 0x8400_0009;

fn w(s: &str) -> Vec<&str> {
    s.split_whitespace().collect()
}
fn engines() -> &'static [&'static str] {
    if cfg!(all(
        target_arch = "x86_64",
        any(windows, target_os = "linux")
    )) {
        &["jit", "interp"]
    } else {
        &["interp"]
    }
}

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
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = root.join(format!("cli-arm64-r2-{}-{seq}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn write_bin(&self, name: &str, bytes: &[u8]) {
        fs::write(self.0.join(name), bytes).unwrap();
    }
    fn run_line(&self, line: &str, expected: i32) -> (String, String) {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_fyrun"));
        cmd.current_dir(&self.0)
            .args(w(line))
            .stdin(Stdio::null())
            .stdout(File::create(self.0.join("out")).unwrap())
            .stderr(File::create(self.0.join("err")).unwrap());
        let outcome = ManagedChild::spawn(&mut cmd)
            .unwrap()
            .wait_or_terminate(Duration::from_secs(30))
            .unwrap();
        let out = fs::read_to_string(self.0.join("out")).unwrap();
        let err = fs::read_to_string(self.0.join("err")).unwrap();
        assert!(
            outcome.confirmed_dead_after_drop && !outcome.timed_out,
            "{err}"
        );
        assert_eq!(outcome.exit_code, Some(expected), "err={err} out={out}");
        (out, err)
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        if let Err(e) = fs::remove_dir_all(&self.0) {
            eprintln!("remove {:?}: {e}", self.0);
        }
    }
}

#[derive(Default)]
struct Asm(Vec<u32>);
impl Asm {
    fn emit(&mut self, insn: u32) {
        self.0.push(insn);
    }
    fn nop(&mut self) {
        self.emit(0xD503_201F);
    }
    fn wfi(&mut self) {
        self.emit(0xD503_207F);
    }
    fn hvc(&mut self, imm: u16) {
        self.emit(0xD400_0002 | (u32::from(imm) << 5));
    }
    fn strb(&mut self, rt: u32, rn: u32) {
        self.emit(0x3900_0000 | (rn << 5) | rt);
    }
    fn str64(&mut self, rt: u32, rn: u32) {
        self.emit(0xF900_0000 | (rn << 5) | rt);
    }
    fn ldr64(&mut self, rt: u32, rn: u32) {
        self.emit(0xF940_0000 | (rn << 5) | rt);
    }
    fn sub_imm(&mut self, rd: u32, rn: u32, imm: u32) {
        self.emit(0xD100_0000 | (imm << 10) | (rn << 5) | rd);
    }
    fn add_imm(&mut self, rd: u32, rn: u32, imm: u32) {
        self.emit(0x9100_0000 | (imm << 10) | (rn << 5) | rd);
    }
    fn cmp_imm(&mut self, rn: u32, imm: u32) {
        self.emit(0xF100_0000 | (imm << 10) | (rn << 5) | 31);
    }
    fn b_ne(&mut self, off: i32) {
        self.emit(0x5400_0001 | (((off as u32) & 0x7_FFFF) << 5));
    }
    fn b_rel(&mut self, off: i32) {
        self.emit(0x1400_0000 | ((off as u32) & 0x03FF_FFFF));
    }
    fn movz(&mut self, rd: u32, imm: u16, hw: u32) {
        self.emit(0xD280_0000 | (hw << 21) | (u32::from(imm) << 5) | rd);
    }
    fn mov_imm(&mut self, rd: u32, val: u64) {
        self.movz(rd, val as u16, 0);
        for hw in 1..4u32 {
            let chunk = (val >> (hw * 16)) as u16;
            if chunk != 0 {
                self.emit(0xF280_0000 | (hw << 21) | (u32::from(chunk) << 5) | rd);
            }
        }
    }
    fn store_u64(&mut self, addr: u64, val: u64) {
        self.mov_imm(10, addr);
        self.mov_imm(11, val);
        self.str64(11, 10);
    }
    fn spin_eq(&mut self, addr_r: u32, val_r: u32, addr: u64, expected: u32) {
        self.mov_imm(addr_r, addr);
        self.ldr64(val_r, addr_r);
        self.cmp_imm(val_r, expected);
        self.b_ne(-2);
    }
    fn delay(&mut self, reg: u32, iters: u64) {
        self.mov_imm(reg, iters);
        self.sub_imm(reg, reg, 1);
        self.cmp_imm(reg, 0);
        self.b_ne(-2);
    }
    fn puts(&mut self, uart: u32, tmp: u32, text: &str) {
        self.mov_imm(uart, PL011_BASE);
        for &byte in text.as_bytes() {
            self.movz(tmp, u16::from(byte), 0);
            self.strb(tmp, uart);
        }
    }
    fn cpu_on(&mut self, vcpu: u64, entry: u64, ctx: u64) {
        self.mov_imm(0, PSCI_CPU_ON_64);
        self.mov_imm(1, vcpu);
        self.mov_imm(2, entry);
        self.mov_imm(3, ctx);
        self.hvc(0);
    }
    fn psci(&mut self, id: u64) {
        self.mov_imm(0, id);
        self.hvc(0);
    }
    fn pad_to(&mut self, byte_len: usize) {
        assert!(self.0.len() * 4 <= byte_len);
        while self.0.len() * 4 < byte_len {
            self.nop();
        }
    }
    fn bytes(&self) -> Vec<u8> {
        self.0.iter().flat_map(|insn| insn.to_le_bytes()).collect()
    }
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
fn r2_polish_and_jit_snapshot_roundtrip() {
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
