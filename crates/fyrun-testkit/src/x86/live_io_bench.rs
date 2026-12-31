//! Live I/O benchmark runner. Only freshly allocated RAW files are visible to the two guests.
pub use super::live_io_report::LiveIoConfig;
use super::live_io_report::{Engine, Guest, IDLE_MS, ORDER, PORT_READS, READS, Trial, Window};
use super::{
    LiveIoReport, OwnedTempDir, Q35_BLOCK_SIZE, VmBootCompareConfig, build_fyrun_command,
    build_qemu_command, parse_reims_log_file,
};
use crate::process::ManagedChild;
use crate::quiet_window::SINGLE_CORE_MAX_BG_CPU_PCT;
use fyrun_host::{ContainedProcess, ProcessSpec};
use fyrun_types::VmmError;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
type Result<T> = std::result::Result<T, VmmError>;

fn error(e: impl std::fmt::Display) -> VmmError {
    VmmError::Device(format!("live_io: {e}"))
}

impl LiveIoConfig {
    pub fn discover() -> Self {
        let env_path = |names: &[&str]| {
            names
                .iter()
                .find_map(|name| std::env::var_os(name).filter(|v| !v.is_empty()))
                .map(PathBuf::from)
        };
        let find_on_path = |bin: &str| {
            let exe = format!("{bin}{}", std::env::consts::EXE_SUFFIX);
            std::env::split_paths(&std::env::var_os("PATH")?)
                .map(|p| p.join(&exe))
                .find(|p| p.is_file())
        };
        let images = env_path(&["FYRUN_TEST_IMAGES_DIR"]).unwrap_or_default();
        let qemu = env_path(&["FYRUN_QEMU_X86", "QEMU_X86_64"])
            .or_else(|| find_on_path("qemu-system-x86_64"))
            .unwrap_or_else(|| {
                PathBuf::from(format!(
                    "qemu-system-x86_64{}",
                    std::env::consts::EXE_SUFFIX
                ))
            });
        let reims = env_path(&["FYRUN_BIN", "REIMS_E006_VMM"]).unwrap_or_else(|| {
            PathBuf::from(format!(
                "{ROOT}/.debug/target/release/fyrun{}",
                std::env::consts::EXE_SUFFIX
            ))
        });
        Self {
            kernel: images.join("linux"),
            initrd: images.join("hd-media-initrd.gz"),
            reims,
            qemu,
            memory_mib: 512,
            vcpus: 2,
            output: env_path(&["FYRUN_E006_OUT", "REIMS_E006_OUT"])
                .unwrap_or_else(|| PathBuf::from(".debug/e006.json")),
        }
    }

    pub fn output_path(&self) -> Result<PathBuf> {
        if self.output.parent() != Some(Path::new(".debug"))
            || self.output.extension().is_none_or(|s| s != "json")
            || self.output.to_string_lossy().contains(':')
        {
            return Err(error("FYRUN_E006_OUT must be .debug/<name>.json"));
        }
        Ok(Path::new(ROOT).join(&self.output))
    }
}

// Freestanding x86-64 Linux guest fixture. No libc, shell timing, host file benchmark,
// or UART writes in the timed sections. Emit integer nanoseconds only after each batch.
const GUEST_C: &str = r#"
typedef unsigned long U;
static U data[512] __attribute__((aligned(4096))), times[READS];
static char output[READS * 22 + 128];
static U pos;
static long syscall3(long nr, long a, long b, long c) {
    asm volatile("syscall" : "+a"(nr) : "D"(a), "S"(b), "d"(c) : "rcx","r11","memory");
    return nr;
}
static void check(int ok) {
    if (!ok) { syscall3(60, 1, 0, 0); __builtin_unreachable(); }
}
static U now(void) {
    U t[2];
    check(syscall3(228, 1, (long)t, 0) == 0); // CLOCK_MONOTONIC
    return t[0]*1000000000UL + t[1];
}
static void text(const char *s) { while (*s) output[pos++] = *s++; }
static void number(U n) {
    char buf[21]; int p = 0;
    do { buf[p++] = '0' + n%10; n /= 10; } while (n);
    output[pos++] = ' ';
    while (p) output[pos++] = buf[--p];
}
static void emit(void) {
    output[pos++] = '\n';
    check(syscall3(1, 1, (long)output, pos) == (long)pos);
    pos = 0;
}
static void reads(const char *device, U tag, const char *label) {
    long fd = syscall3(2, (long)device, 040000, 0); // O_RDONLY | O_DIRECT
    check(fd >= 0);
    U start = now(), seed = 47;
    for (U i=0; i<READS; i++) {
        seed = (seed*1664525 + 1013904223) & 4095;
        U t = now();
        register U offset asm("r10") = seed * 4096;
        long n = 17; // pread64
        asm volatile("syscall" : "+a"(n) : "D"(fd), "S"(data), "d"(4096), "r"(offset)
                     : "rcx","r11","memory");
        times[i] = now() - t;
        check(n == 4096 && data[0] == tag + seed && data[511] == ~(tag + seed));
    }
    U wall = now() - start;
    text(label); number(wall);
    for (U i=0; i<READS; i++) number(times[i]);
    emit();
}
__attribute__((force_align_arg_pointer,noreturn)) void _start(void) {
    reads("/dev/nvme0n1", 4096, "E006 NVME");
    reads("/dev/vda", 8192, "E006 BLK");
    check(syscall3(16, 1, 0x5409, 1) == 0); // drain tty before testing THRE/TEMT
    check(syscall3(173, 0x3fd, 1, 1) == 0); // ioperm(COM1 line status)
    U start = now(), valid = 0;
    for (U i=0; i<PORT_READS; i++) {
        unsigned char value;
        asm volatile("inb %%dx, %%al" : "=a"(value) : "d"(0x3fd));
        valid += (value & 0xe0) == 0x60;
    }
    U wall = now() - start;
    check(valid == PORT_READS);
    text("E006 INB"); number(valid); number(wall); emit();
    syscall3(60, 0, 0, 0);
    __builtin_unreachable();
}
"#;

const INIT: &str = r#"#!/bin/sh
set -eu
export PATH=/usr/sbin:/usr/bin:/sbin:/bin
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
echo 1 >/proc/sys/kernel/printk
modprobe virtio_blk
modprobe nvme
while [ ! -b /dev/nvme0n1 ] || [ ! -b /dev/vda ]; do sleep 1; done
read online </sys/devices/system/cpu/online
[ "$online" = 0-1 ]
echo E006 READY
sleep 35
echo E006 BUSY
/e006
echo E006 DONE
while :; do sleep 60; done
"#;

fn stop_and_read_stderr(mut process: ContainedProcess) -> Result<String> {
    process.terminate()?; // Close inherited writers before waiting for EOF.
    let mut bytes = Vec::new();
    if let Some(mut pipe) = process.take_stderr() {
        std::io::Read::read_to_end(&mut pipe, &mut bytes).map_err(error)?;
    }
    Ok(String::from_utf8_lossy(&bytes).trim().to_owned())
}

fn finish(mut process: ContainedProcess, task: &str) -> Result<()> {
    let status = process.wait_timeout(Duration::from_secs(15))?;
    if status == Some(0) {
        return process.terminate();
    }
    let detail = stop_and_read_stderr(process)?;
    let reason = exit_reason(status);
    Err(error(format!("{task} {reason}, stderr: {detail}")))
}

fn exit_reason(status: Option<i32>) -> String {
    status.map_or_else(|| "timeout".into(), |code| format!("exit {code}"))
}

fn append_entry(out: &mut Vec<u8>, name: &str, data: &[u8], inode: u32) {
    let size = data.len() as u32;
    let namesize = name.len() as u32 + 1;
    let fields = [inode, 0o100755, 0, 0, 1, 0, size, 0, 0, 0, 0, namesize, 0];
    out.extend_from_slice(b"070701");
    for field in fields {
        out.extend_from_slice(format!("{field:08x}").as_bytes());
    }
    out.extend_from_slice(name.as_bytes());
    out.push(0);
    out.resize(out.len().next_multiple_of(4), 0);
    out.extend_from_slice(data);
    out.resize(out.len().next_multiple_of(4), 0);
}

fn prepare(cfg: &LiveIoConfig, dir: &Path) -> Result<VmBootCompareConfig> {
    fs::write(dir.join("guest.c"), GUEST_C).map_err(error)?;
    let compile = ProcessSpec::new("clang")
        .capture_output(true)
        .current_dir(dir)
        .arg("--target=x86_64-linux-gnu")
        .args(["-ffreestanding", "-fno-stack-protector"])
        .args(["-O2", "-c", "guest.c", "-o", "guest.o"])
        .arg(format!("-DREADS={READS}"))
        .arg(format!("-DPORT_READS={PORT_READS}"));
    finish(ContainedProcess::spawn(compile)?, "clang")?;
    let link = ProcessSpec::new("ld.lld.exe")
        .capture_output(true)
        .current_dir(dir)
        .args(["-m", "elf_x86_64", "-static", "-o", "guest", "guest.o"]);
    finish(ContainedProcess::spawn(link)?, "ld.lld")?;
    let mut image = fs::read(&cfg.initrd).map_err(error)?;
    image.resize(image.len().next_multiple_of(4), 0);
    append_entry(&mut image, "init", INIT.as_bytes(), 1);
    append_entry(
        &mut image,
        "e006",
        &fs::read(dir.join("guest")).map_err(error)?,
        2,
    );
    append_entry(&mut image, "TRAILER!!!", &[], 0);
    let initrd = dir.join("initrd");
    fs::write(&initrd, image).map_err(error)?;

    for (name, base) in [("nvme", 4096_u64), ("blk", 8192)] {
        let mut disk = File::create_new(dir.join(name)).map_err(error)?;
        let mut block = [0_u8; Q35_BLOCK_SIZE];
        for tag in base..base + 4096 {
            super::q35_fixtures::fill_block(&mut block, tag);
            block[..8].copy_from_slice(&tag.to_le_bytes());
            block[Q35_BLOCK_SIZE - 8..].copy_from_slice(&(!tag).to_le_bytes());
            disk.write_all(&block).map_err(error)?;
        }
        disk.sync_all().map_err(error)?;
    }
    let mut boot = VmBootCompareConfig::standard(cfg.kernel.clone(), initrd, dir.into());
    boot.memory_mib = cfg.memory_mib;
    boot.vcpus = cfg.vcpus;
    boot.idle_window_ms = IDLE_MS;
    boot.idle_marker = "E006 READY".into();
    Ok(boot)
}

fn command(
    cfg: &LiveIoConfig,
    boot: &VmBootCompareConfig,
    engine: Engine,
    serial: &Path,
) -> Command {
    let nvme = boot.scratch_dir.join("nvme");
    let blk = boot.scratch_dir.join("blk");
    match engine {
        Engine::FyRun => {
            let mut cmd = build_fyrun_command(&cfg.reims, boot, serial);
            cmd.args(["--no-rng", "--nvme"])
                .arg(nvme)
                .arg("--disk")
                .arg(format!("{},ro", blk.display()));
            cmd
        }
        Engine::QemuWhpx => {
            let mut cmd = build_qemu_command(&cfg.qemu, boot, serial);
            cmd.args([
                "-machine",
                "q35",
                "-nic",
                "none",
                "-vga",
                "none",
                "-no-reboot",
            ]);
            for (id, path, device) in [
                ("n", nvme, "nvme,serial=E006"),
                ("b", blk, "virtio-blk-pci"),
            ] {
                cmd.arg("-drive")
                    .arg(format!(
                        "file={},if=none,id={id},format=raw,readonly=on",
                        path.display()
                    ))
                    .arg("-device")
                    .arg(format!("{device},drive={id}"));
            }
            cmd
        }
    }
}

// The inner monitor conservatively includes VM CPU time as well.
const MONITOR: &str = r#"
import ctypes, hashlib, json, os, sys, time, pathlib, winreg, job_monitor
root = pathlib.Path(sys.argv[1])
limit = float(sys.argv[2])
class _MemStatus(ctypes.Structure):
    _fields_ = [("len", ctypes.c_uint32), ("load", ctypes.c_uint32),
                ("tp", ctypes.c_uint64), ("ap", ctypes.c_uint64),
                ("tf", ctypes.c_uint64), ("af", ctypes.c_uint64),
                ("tv", ctypes.c_uint64), ("av", ctypes.c_uint64), ("ae", ctypes.c_uint64)]
def telemetry(secs, max_cpu):
    sampler = job_monitor.CpuSampler()
    time.sleep(secs)
    sample = sampler.sample()
    ms = _MemStatus(len=ctypes.sizeof(_MemStatus))
    ctypes.windll.kernel32.GlobalMemoryStatusEx(ctypes.byref(ms))
    return dict(cpu_pct=round(sample['host_cpu_pct'], 2),
                free_ram_gib=round(ms.ap / (1 << 30), 2),
                contaminated=sample['host_cpu_pct'] > max_cpu)
def identity():
    with winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE,
            r'SYSTEM\CurrentControlSet\Control\Power\User\PowerSchemes') as key:
        plan = winreg.QueryValueEx(key, 'ActivePowerScheme')[0]
    hashes = []
    for path in sys.argv[3:]:
        with open(path, 'rb') as f:
            hashes.append(hashlib.file_digest(f, 'sha256').hexdigest())
    return dict(power_plan=plan, cpu=os.environ['PROCESSOR_IDENTIFIER'],
                windows=sys.getwindowsversion().build, sha256=hashes)
host = identity()
before = telemetry(1, limit)
if before['contaminated'] or before['free_ram_gib'] < 8:
    (root / 'rejected').write_text(json.dumps(before))
    sys.exit(75)
with job_monitor.BackgroundMonitor(4, max_bg_cpu=limit) as monitor:
    (root / 'ready').touch()
    while not (root / 'stop').exists():
        time.sleep(.05)
after = telemetry(1, limit)
if host != identity():
    sys.exit(76)
result = dict(monitor.summary(), before=before, after=after, host=host, exclusive=True)
(root / 'window').write_text(json.dumps(result), encoding='utf8')
"#;

fn transcript(path: &Path) -> Result<String> {
    match fs::read(path) {
        Ok(data) => Ok(String::from_utf8_lossy(&data).into_owned()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(error(e)),
    }
}

fn wait_marker(vm: &mut ManagedChild, serial: &Path, marker: &str, ms: u64) -> Result<String> {
    let start = Instant::now();
    loop {
        let log = transcript(serial)?;
        if let Some(status) = vm.try_wait()? {
            return Err(error(format!("VM exited {status} before {marker}")));
        }
        if Guest::has_marker(&log, marker) {
            return Ok(log);
        }
        if start.elapsed() >= Duration::from_millis(ms) || log.contains("Kernel panic") {
            let tail: Vec<_> = log.lines().rev().take(6).collect();
            return Err(error(format!("failed waiting for {marker}: {tail:?}")));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn start_monitor(spec: ProcessSpec, dir: &Path) -> Result<ContainedProcess> {
    let mut monitor = ContainedProcess::spawn(spec.capture_output(true))?;
    let start = Instant::now();
    loop {
        let status = monitor.try_wait()?;
        if status.is_some() || start.elapsed() >= Duration::from_secs(10) {
            let stderr = stop_and_read_stderr(monitor)?;
            let rejected = transcript(&dir.join("rejected"))?;
            return Err(error(format!(
                "host monitor {} before ready (require --quiet-window and quiet host) {rejected}\nstderr: {stderr}",
                exit_reason(status)
            )));
        }
        if dir.join("ready").try_exists().map_err(error)? {
            return Ok(monitor);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn trial(
    cfg: &LiveIoConfig,
    boot: &VmBootCompareConfig,
    engine: Engine,
    dir: &Path,
) -> Result<Trial> {
    let spec = ProcessSpec::new("python")
        .args(["-B", "-c", MONITOR])
        .arg(dir)
        .arg(SINGLE_CORE_MAX_BG_CPU_PCT.to_string())
        .args([&cfg.kernel, &boot.initrd, &cfg.reims, &cfg.qemu])
        .current_dir(Path::new(ROOT).join("tools/checks"));
    let monitor = start_monitor(spec, dir)?;
    let serial = dir.join("serial");
    let stderr = dir.join("stderr");
    let mut cmd = command(cfg, boot, engine, &serial);
    cmd.stderr(File::create_new(&stderr).map_err(error)?);
    let start = Instant::now();
    let mut vm = ManagedChild::spawn(&mut cmd)?;
    wait_marker(&mut vm, &serial, &boot.idle_marker, boot.boot_timeout_ms)?;
    let boot_ms = start.elapsed().as_secs_f64() * 1000.;
    std::thread::sleep(Duration::from_millis(boot.settle_ms));
    let a = vm.sample_cpu()?;
    let b = Trial::idle_end(a.wall_ms, boot.idle_window_ms, |delay| {
        std::thread::sleep(delay);
        vm.sample_cpu()
    })?;
    if transcript(&serial)?.contains("E006 BUSY") {
        return Err(error("guest work overlapped idle sample"));
    }
    let log = wait_marker(&mut vm, &serial, "E006 DONE", 30_000)?;
    let outcome = vm.wait_or_terminate(Duration::ZERO)?;
    if !outcome.confirmed_dead_after_drop {
        return Err(error("VM process survived teardown"));
    }
    fs::write(dir.join("stop"), []).map_err(error)?;
    finish(monitor, "host monitor")?;
    let window: Window =
        serde_json::from_slice(&fs::read(dir.join("window")).map_err(error)?).map_err(error)?;
    Ok(Trial {
        engine,
        pid: outcome.pid,
        confirmed_dead_after_drop: outcome.confirmed_dead_after_drop,
        boot_ms,
        idle_cpu_ms: b.total_cpu_ms - a.total_cpu_ms,
        idle_wall_ms: b.wall_ms - a.wall_ms,
        guest: Guest::parse(&log)?,
        window,
        whpx_warnings: parse_reims_log_file(&stderr)?.whpx_warnings,
    })
}

/// Requires a dedicated cargo_slot.py --quiet-window. Dirty results have no speedups.
pub fn run_live_io_bench(cfg: &LiveIoConfig) -> Result<LiveIoReport> {
    if !cfg!(all(windows, target_arch = "x86_64")) {
        return Err(VmmError::Unsupported(
            "live_io_bench requires Windows x86-64 WHPX",
        ));
    }
    if cfg!(debug_assertions) {
        return Err(error("build live_io_bench with --release"));
    }
    #[cfg(all(windows, target_arch = "x86_64"))]
    super::whp_probe::probe_capabilities()?;
    let output = cfg.output_path()?;
    cfg.check_parity()?;
    if output.try_exists().map_err(error)?
        || output.with_extension("md").try_exists().map_err(error)?
    {
        return Err(error("choose a fresh FYRUN_E006_OUT name"));
    }
    for (var, path) in [
        ("FYRUN_TEST_IMAGES_DIR (linux)", &cfg.kernel),
        ("FYRUN_TEST_IMAGES_DIR (hd-media-initrd.gz)", &cfg.initrd),
        ("FYRUN_BIN", &cfg.reims),
        ("FYRUN_QEMU_X86", &cfg.qemu),
    ] {
        if !path.is_absolute() || !path.is_file() {
            return Err(error(format!(
                "missing absolute input {} (set {var})",
                path.display()
            )));
        }
    }
    let owned = OwnedTempDir::create(&Path::new(ROOT).join(".debug/oracle/amd64"), "live_io")?;
    let boot = prepare(cfg, owned.path())?;
    let mut trials = Vec::new();
    for (i, engine) in ORDER.into_iter().enumerate() {
        let dir = owned.path().join(i.to_string());
        fs::create_dir(&dir).map_err(error)?;
        let run = trial(cfg, &boot, engine, &dir).map_err(|e| {
            error(format!(
                "{engine:?} run {i}: {e}, stderr: {:?}",
                transcript(&dir.join("stderr"))
            ))
        })?;
        trials.push(run);
    }
    let report = LiveIoReport::build(cfg.clone(), trials)?;
    let json = serde_json::to_vec_pretty(&report).map_err(error)?;
    let mut md = File::create_new(output.with_extension("md")).map_err(error)?;
    md.write_all(report.markdown().as_bytes()).map_err(error)?;
    File::create_new(output)
        .map_err(error)?
        .write_all(&json)
        .map_err(error)?;
    Ok(report)
}

#[cfg(all(test, windows, target_arch = "x86_64"))]
#[test]
#[ignore = "local hd-media and clang64 required, no VM launch"]
fn live_io_fixture_smoke() -> Result<()> {
    let cfg = LiveIoConfig::discover();
    let owned = OwnedTempDir::create(&Path::new(ROOT).join(".debug"), "fixture")?;
    let boot = prepare(&cfg, owned.path())?;
    let elf = fs::read(owned.path().join("guest")).map_err(error)?;
    assert_eq!(&elf[..5], b"\x7fELF\x02");
    assert_eq!(&elf[18..20], &[62, 0]);
    for engine in [Engine::FyRun, Engine::QemuWhpx] {
        let cmd = command(&cfg, &boot, engine, &owned.path().join("log"));
        assert!(cmd.get_args().any(|arg| arg == boot.initrd));
        for disk in ["nvme", "blk"] {
            let path = owned.path().join(disk);
            assert_eq!(fs::metadata(&path).map_err(error)?.len(), 16 << 20);
            assert!(
                cmd.get_args()
                    .any(|arg| arg.to_string_lossy().contains(&*path.to_string_lossy()))
            );
        }
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn early_monitor_failure_captures_stderr_and_reaps_tree() -> Result<()> {
    let dir = OwnedTempDir::create(&Path::new(ROOT).join(".debug"), "monitor")?;
    let python = if cfg!(windows) { "python" } else { "python3" };
    let script = r#"
import os, subprocess, sys
child = subprocess.Popen([sys.executable, '-B', '-c', 'import time; time.sleep(30)'])
print("preflight failed", os.getpid(), child.pid, file=sys.stderr)
sys.exit(42)
"#;
    let spec = ProcessSpec::new(python).args(["-B", "-c", script]);
    let msg = start_monitor(spec, dir.path()).err().unwrap().to_string();
    assert!(msg.contains("host monitor exit 42 before ready"), "{msg}");
    let (_, pids) = msg.split_once("stderr: preflight failed ").unwrap();
    let pids: Vec<_> = pids.split_whitespace().collect();
    assert_eq!(pids.len(), 2);
    for pid in pids {
        assert!(!crate::process::is_pid_alive(pid.parse().unwrap()));
    }
    Ok(())
}
