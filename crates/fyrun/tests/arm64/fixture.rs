//! Common runner and guest instruction encodings for CLI scenarios.
use fyrun_machine_arm64::platform::{ENTRY_DEFAULT_OFFSET, PL011_BASE, RAM_BASE};
use fyrun_testkit::process::ManagedChild;
use std::{
    fs::{self, File},
    path::PathBuf,
    process::{Command, Stdio},
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};

pub(super) const ENTRY_PA: u64 = RAM_BASE + ENTRY_DEFAULT_OFFSET;
pub(super) const SEC_OFFSET: usize = 0x200;
pub(super) const SEC_PA: u64 = ENTRY_PA + SEC_OFFSET as u64;
pub(super) const FLAG_READY: u64 = RAM_BASE + 0x2000;
pub(super) const FLAG_GO: u64 = RAM_BASE + 0x2008;
pub(super) const FLAG_DONE: u64 = RAM_BASE + 0x2010;
pub(super) const PSCI_CPU_OFF: u64 = 0x8400_0002;
pub(super) const PSCI_CPU_ON_64: u64 = 0xC400_0003;
pub(super) const PSCI_SYSTEM_OFF: u64 = 0x8400_0008;
pub(super) const PSCI_SYSTEM_RESET: u64 = 0x8400_0009;

pub(super) fn w(cmdline: &str) -> Vec<&str> {
    cmdline.split_whitespace().collect()
}
pub(super) fn engines() -> &'static [&'static str] {
    if cfg!(all(
        target_arch = "x86_64",
        any(windows, target_os = "linux")
    )) {
        &["jit", "interp"]
    } else {
        &["interp"]
    }
}

pub(super) struct Rig(pub(super) PathBuf, Duration);
impl Rig {
    pub(super) fn new() -> Self {
        Self::with_timeout(Duration::from_secs(30))
    }
    pub(super) fn with_timeout(timeout: Duration) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join(".debug/tmp");
        fs::create_dir_all(&root).unwrap();
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = root.join(format!("cli-arm64-{}-{seq}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path, timeout)
    }
    pub(super) fn write_bin(&self, name: &str, bytes: &[u8]) {
        fs::write(self.0.join(name), bytes).unwrap();
    }
    pub(super) fn check(&self, args: &[&str], expected_code: i32) -> (String, String) {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_fyrun"));
        cmd.current_dir(&self.0)
            .args(args)
            .stdin(Stdio::null())
            .stdout(File::create(self.0.join("out")).unwrap())
            .stderr(File::create(self.0.join("err")).unwrap());
        let outcome = ManagedChild::spawn(&mut cmd)
            .unwrap()
            .wait_or_terminate(self.1)
            .unwrap();
        let stdout = fs::read_to_string(self.0.join("out")).unwrap();
        let stderr = fs::read_to_string(self.0.join("err")).unwrap();
        assert!(
            outcome.confirmed_dead_after_drop && !outcome.timed_out,
            "{stderr}"
        );
        assert_eq!(
            outcome.exit_code,
            Some(expected_code),
            "err={stderr} out={stdout}"
        );
        (stdout, stderr)
    }
    pub(super) fn run_line(&self, line: &str, code: i32) -> (String, String) {
        self.check(&w(line), code)
    }
    pub(super) fn has_no_partials(&self) -> bool {
        fs::read_dir(&self.0).unwrap().all(|e| {
            !e.unwrap()
                .path()
                .extension()
                .is_some_and(|x| x == "partial")
        })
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
pub(super) struct Asm(pub(super) Vec<u32>);
impl Asm {
    pub(super) fn emit(&mut self, insn: u32) {
        self.0.push(insn);
    }
    pub(super) fn nop(&mut self) {
        self.emit(0xD503_201F);
    }
    pub(super) fn wfi(&mut self) {
        self.emit(0xD503_207F);
    }
    pub(super) fn hvc0(&mut self) {
        self.hvc(0);
    }
    pub(super) fn strb(&mut self, rt: u32, rn: u32) {
        self.emit(0x3900_0000 | (rn << 5) | rt);
    }
    pub(super) fn str64(&mut self, rt: u32, rn: u32) {
        self.emit(0xF900_0000 | (rn << 5) | rt);
    }
    pub(super) fn ldr64(&mut self, rt: u32, rn: u32) {
        self.emit(0xF940_0000 | (rn << 5) | rt);
    }
    pub(super) fn sub_imm(&mut self, rd: u32, rn: u32, imm: u32) {
        self.emit(0xD100_0000 | (imm << 10) | (rn << 5) | rd);
    }
    pub(super) fn cmp_imm(&mut self, rn: u32, imm: u32) {
        self.emit(0xF100_0000 | (imm << 10) | (rn << 5) | 31);
    }
    pub(super) fn b_ne(&mut self, off: i32) {
        self.emit(0x5400_0001 | (((off as u32) & 0x7_FFFF) << 5));
    }
    pub(super) fn b_rel(&mut self, off: i32) {
        self.emit(0x1400_0000 | ((off as u32) & 0x03FF_FFFF));
    }
    pub(super) fn movz(&mut self, rd: u32, imm: u16, hw: u32) {
        self.emit(0xD280_0000 | (hw << 21) | (u32::from(imm) << 5) | rd);
    }
    pub(super) fn mov_imm(&mut self, rd: u32, val: u64) {
        self.movz(rd, val as u16, 0);
        for hw in 1..4u32 {
            let chunk = (val >> (hw * 16)) as u16;
            if chunk != 0 {
                self.emit(0xF280_0000 | (hw << 21) | (u32::from(chunk) << 5) | rd);
            }
        }
    }
    pub(super) fn puts(&mut self, uart: u32, tmp: u32, text: &str) {
        self.mov_imm(uart, PL011_BASE);
        for &byte in text.as_bytes() {
            self.movz(tmp, u16::from(byte), 0);
            self.strb(tmp, uart);
        }
    }
    pub(super) fn spin_eq(&mut self, addr_r: u32, val_r: u32, addr: u64, expected: u32) {
        self.mov_imm(addr_r, addr);
        self.ldr64(val_r, addr_r);
        self.cmp_imm(val_r, expected);
        self.b_ne(-2);
    }
    pub(super) fn delay(&mut self, reg: u32, iters: u64) {
        self.mov_imm(reg, iters);
        self.sub_imm(reg, reg, 1);
        self.cmp_imm(reg, 0);
        self.b_ne(-2);
    }
    pub(super) fn store_u64(&mut self, addr: u64, val: u64) {
        self.mov_imm(10, addr);
        self.mov_imm(11, val);
        self.str64(11, 10);
    }
    pub(super) fn cpu_on(&mut self, vcpu: u64, entry: u64, ctx: u64) {
        self.mov_imm(0, PSCI_CPU_ON_64);
        self.mov_imm(1, vcpu);
        self.mov_imm(2, entry);
        self.mov_imm(3, ctx);
        self.hvc0();
    }
    pub(super) fn psci(&mut self, id: u64) {
        self.mov_imm(0, id);
        self.hvc0();
    }
    pub(super) fn pad_to(&mut self, byte_len: usize) {
        assert!(self.0.len() * 4 <= byte_len);
        while self.0.len() * 4 < byte_len {
            self.nop();
        }
    }
    pub(super) fn bytes(&self) -> Vec<u8> {
        self.0.iter().flat_map(|insn| insn.to_le_bytes()).collect()
    }
    pub(super) fn hvc(&mut self, imm: u16) {
        self.emit(0xD400_0002 | (u32::from(imm) << 5));
    }
    pub(super) fn add_imm(&mut self, rd: u32, rn: u32, imm: u32) {
        self.emit(0x9100_0000 | (imm << 10) | (rn << 5) | rd);
    }
    pub(super) fn burst(&mut self, ch: u8, count: u64, tail: &str) {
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
}
