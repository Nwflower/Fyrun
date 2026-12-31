//! Lifecycle and stdout backpressure regression tests for `fyrun arm64`.
use fyrun_machine_arm64::platform::{ENTRY_DEFAULT_OFFSET, PL011_BASE, RAM_BASE};
use fyrun_testkit::process::ManagedChild;
use std::fs::{self, File};
use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

const ENTRY_PA: u64 = RAM_BASE + ENTRY_DEFAULT_OFFSET;
const SEC_OFFSET: usize = 0x200;
const SEC_PA: u64 = ENTRY_PA + SEC_OFFSET as u64;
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

struct ChildGuard(Option<Child>);
impl ChildGuard {
    fn wait_bounded(&mut self, timeout: Duration) -> Option<i32> {
        let deadline = Instant::now() + timeout;
        let child = self.0.as_mut().unwrap();
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                let _ = self.0.take();
                return status.code();
            }
            assert!(Instant::now() < deadline, "child timed out");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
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
        let path = root.join(format!("cli-arm64-r3-{}-{seq}", std::process::id()));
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
            .wait_or_terminate(Duration::from_secs(60))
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
    fn hvc0(&mut self) {
        self.emit(0xD400_0002);
    }
    fn strb(&mut self, rt: u32, rn: u32) {
        self.emit(0x3900_0000 | (rn << 5) | rt);
    }
    fn sub_imm(&mut self, rd: u32, rn: u32, imm: u32) {
        self.emit(0xD100_0000 | (imm << 10) | (rn << 5) | rd);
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
    fn puts(&mut self, uart: u32, tmp: u32, text: &str) {
        self.mov_imm(uart, PL011_BASE);
        for &byte in text.as_bytes() {
            self.movz(tmp, u16::from(byte), 0);
            self.strb(tmp, uart);
        }
    }
    fn burst(&mut self, ch: u8, count: u64, tail: &str) {
        self.mov_imm(10, PL011_BASE);
        self.movz(11, u16::from(ch), 0);
        self.mov_imm(12, count);
        let lp = self.0.len();
        self.strb(11, 10);
        self.sub_imm(12, 12, 1);
        self.cmp_imm(12, 0);
        self.b_ne(lp as i32 - self.0.len() as i32);
        self.puts(10, 11, tail);
    }
    fn psci(&mut self, id: u64) {
        self.mov_imm(0, id);
        self.hvc0();
    }
    fn cpu_on(&mut self, vcpu: u64, entry: u64, ctx: u64) {
        self.mov_imm(0, PSCI_CPU_ON_64);
        self.mov_imm(1, vcpu);
        self.mov_imm(2, entry);
        self.mov_imm(3, ctx);
        self.hvc0();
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
fn r2_b01_unpaced_1mib_burst_lossless_jit_and_interp() {
    let r = Rig::new();
    let mut img = Asm::default();
    img.burst(b'A', 1 << 20, "MARK");
    img.psci(PSCI_SYSTEM_OFF);
    r.write_bin("burst1m.bin", &img.bytes());
    for (idx, engine) in engines().iter().enumerate() {
        let log = format!("burst1m-{idx}.log");
        let cmd = format!(
            "arm64 --image burst1m.bin --memory-mib 32 --engine {engine} --budget 12000000 --expect MARK --serial-log {log} --quiet-serial"
        );
        let (_, err) = r.run_line(&cmd, 0);
        assert!(err.contains("matched=true"), "{engine}: {err}");
        let got = fs::read(r.0.join(&log)).unwrap();
        assert_eq!(got.len(), (1 << 20) + 4, "{engine}: got {}", got.len());
        assert_eq!(&got[1 << 20..], b"MARK", "{engine}");
        assert!(got[..1 << 20].iter().all(|&b| b == b'A'), "{engine}");
    }
}

fn parse_kv_u64(stderr: &str, key: &str) -> u64 {
    stderr
        .split_whitespace()
        .find_map(|tok| tok.strip_prefix(key)?.parse::<u64>().ok())
        .unwrap_or_else(|| panic!("missing {key} in stderr: {stderr}"))
}

#[test]
fn r3_b01_in_flight_unwritten_bytes_exact_accounting() {
    let r = Rig::new();
    let mut img = Asm::default();
    img.burst(b'Q', 160_000, "");
    img.wfi();
    img.b_rel(-1);
    r.write_bin("q160k.bin", &img.bytes());
    for engine in engines() {
        let err_path = r.0.join(format!("q160k-{engine}.err"));
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_fyrun"));
        cmd.current_dir(&r.0)
            .args(w(&format!(
                "arm64 --image q160k.bin --memory-mib 32 --engine {engine} --timeout-secs 5"
            )))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(File::create(&err_path).unwrap());
        let mut guard = ChildGuard(Some(cmd.spawn().unwrap()));
        let mut stdout = guard.0.as_mut().unwrap().stdout.take().unwrap();
        let mut head = vec![0u8; 4096];
        stdout.read_exact(&mut head).unwrap();
        let code = guard.wait_bounded(Duration::from_secs(12));
        let mut rest = Vec::new();
        stdout.read_to_end(&mut rest).unwrap();
        let err = fs::read_to_string(&err_path).unwrap();
        assert_eq!(code, Some(0), "{engine}: {err}");
        let total = parse_kv_u64(&err, "PL011=");
        let dropped = parse_kv_u64(&err, "dropped_bytes=");
        let unwritten = parse_kv_u64(&err, "unwritten_bytes=");
        let received = (head.len() + rest.len()) as u64;
        assert!(
            total > 65_536 && unwritten > 0,
            "{engine}: total={total} rec={received} err={err}"
        );
        assert_eq!(
            received + dropped + unwritten,
            total,
            "{engine}: rec={received} drop={dropped} unw={unwritten} total={total} err={err}"
        );
    }
}

#[test]
fn r2_b02_closed_pipe_and_r3_b02_no_timeout_slow_reader() {
    let r = Rig::new();
    let mut small = Asm::default();
    small.puts(10, 11, "X");
    small.psci(PSCI_SYSTEM_OFF);
    r.write_bin("small.bin", &small.bytes());
    let mut big = Asm::default();
    big.burst(b'B', 2 << 20, "END");
    big.psci(PSCI_SYSTEM_OFF);
    r.write_bin("big.bin", &big.bytes());

    // Closed stdout pipe: single small write AND >1 MiB burst must ALWAYS exit 1.
    for (bin, budget) in [("small.bin", 10_000), ("big.bin", 15_000_000)] {
        let err_path = r.0.join(format!("closed-{bin}.err"));
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_fyrun"));
        cmd.current_dir(&r.0)
            .args(w(&format!(
                "arm64 --image {bin} --memory-mib 32 --engine interp --budget {budget}"
            )))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(File::create(&err_path).unwrap());
        let mut guard = ChildGuard(Some(cmd.spawn().unwrap()));
        drop(guard.0.as_mut().unwrap().stdout.take());
        let code = guard.wait_bounded(Duration::from_secs(20));
        let err = fs::read_to_string(&err_path).unwrap();
        assert_eq!(code, Some(1), "{bin}: err={err}");
        assert!(err.contains("stdout write failed"), "{bin}: err={err}");
    }

    // No --timeout-secs: 256 KiB burst + immediate SYSTEM_OFF, 1.5s stall -> 100% lossless.
    let mut slow = Asm::default();
    slow.burst(b'S', 256 << 10, "END");
    slow.psci(PSCI_SYSTEM_OFF);
    r.write_bin("slow.bin", &slow.bytes());
    for engine in engines() {
        let err_path = r.0.join(format!("slow-{engine}.err"));
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_fyrun"));
        cmd.current_dir(&r.0)
            .args(w(&format!(
                "arm64 --image slow.bin --memory-mib 32 --engine {engine} --budget 5000000"
            )))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(File::create(&err_path).unwrap());
        let mut guard = ChildGuard(Some(cmd.spawn().unwrap()));
        let mut stdout = guard.0.as_mut().unwrap().stdout.take().unwrap();
        std::thread::sleep(Duration::from_millis(1500));
        let mut received = Vec::new();
        stdout.read_to_end(&mut received).unwrap();
        let code = guard.wait_bounded(Duration::from_secs(10));
        let err = fs::read_to_string(&err_path).unwrap();
        assert_eq!(code, Some(0), "{engine}: {err}");
        assert!(!err.contains("backpressure"), "{engine}: {err}");
        assert_eq!(received.len(), (256 << 10) + 3, "{engine}: {err}");
        assert!(received.ends_with(b"END"), "{engine}: {err}");
    }

    // Unread stdout pipe with --timeout-secs exits promptly and reports backpressure.
    let mut flood = Asm::default();
    flood.mov_imm(10, PL011_BASE);
    flood.movz(11, u16::from(b'X'), 0);
    flood.strb(11, 10);
    flood.b_rel(-1);
    r.write_bin("flood.bin", &flood.bytes());
    let err_path = r.0.join("unread.err");
    let t0 = Instant::now();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fyrun"));
    cmd.current_dir(&r.0)
        .args(w(
            "arm64 --image flood.bin --memory-mib 32 --engine interp --timeout-secs 1",
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(File::create(&err_path).unwrap());
    let mut guard = ChildGuard(Some(cmd.spawn().unwrap()));
    let code = guard.wait_bounded(Duration::from_secs(6));
    let err = fs::read_to_string(&err_path).unwrap();
    assert_eq!(code, Some(0), "{err}");
    assert!(t0.elapsed() < Duration::from_secs(4), "{:?}", t0.elapsed());
    assert!(
        err.contains("dropped_bytes=") && err.contains("unwritten_bytes="),
        "{err}"
    );
}

#[test]
fn r3_b03_expect_match_beats_reset_across_slice_and_smp() {
    let r = Rig::new();
    // BSP NOP-slide across the 4096-step slice boundary + GO + immediate PSCI_SYSTEM_RESET.
    for pad in 4084..=4094usize {
        let mut bsp = Asm::default();
        for _ in 0..pad {
            bsp.nop();
        }
        bsp.puts(10, 11, "GO\n");
        bsp.psci(PSCI_SYSTEM_RESET);
        let name = format!("bsp-pad-{pad}.bin");
        r.write_bin(&name, &bsp.bytes());
        for engine in engines() {
            r.run_line(&format!("arm64 --image {name} --memory-mib 32 --engine {engine} --expect GO --quiet-serial"), 0);
            r.run_line(
                &format!("arm64 --image {name} --memory-mib 32 --engine {engine} --quiet-serial"),
                10,
            );
        }
    }
    // Secondary vCPU match + 300-NOP gap + PSCI_SYSTEM_RESET.
    let mut sec = Asm::default();
    sec.cpu_on(1, SEC_PA, 0);
    sec.wfi();
    sec.b_rel(-1);
    sec.pad_to(SEC_OFFSET);
    sec.puts(10, 11, "GO1\n");
    for _ in 0..300 {
        sec.nop();
    }
    sec.psci(PSCI_SYSTEM_RESET);
    sec.b_rel(0);
    r.write_bin("sec-reset.bin", &sec.bytes());
    for engine in engines() {
        r.run_line(&format!("arm64 --image sec-reset.bin --cpus 2 --memory-mib 32 --engine {engine} --expect GO1 --budget 20000000 --timeout-secs 15 --quiet-serial"), 0);
        r.run_line(&format!("arm64 --image sec-reset.bin --cpus 2 --memory-mib 32 --engine {engine} --budget 20000000 --timeout-secs 15 --quiet-serial"), 10);
    }
}

#[test]
fn r2_n01_timeout_overflow_exits_2() {
    let r = Rig::new();
    r.run_line("arm64 --image a --timeout-secs 18446744073709551615", 2);
    r.run_line("arm64 --image a --timeout-secs 31536001", 2);
}
