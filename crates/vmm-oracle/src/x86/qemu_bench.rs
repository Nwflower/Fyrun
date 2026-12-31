//! Same-machine cold boot and steady-state idle CPU comparison harness:
//! `qemu-system-x86_64 -accel whpx` vs `fyrun` on identical read-only Linux netboot images.
//!
//! Uses `ManagedChild` (Windows Job Object `KILL_ON_JOB_CLOSE`) to guarantee zero zombie
//! processes on normal completion, timeout, or error.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use vmm_contracts::VmmError;

use crate::process::{ManagedChild, ProcessCpuSample, is_pid_alive};

/// Shared kernel command line passed identically to QEMU and `fyrun`.
pub const LINUX_BENCH_CMDLINE: &str = "console=ttyS0,115200n8 earlycon=uart8250,io,0x3f8,115200n8";

/// Early userspace boot milestone printed by the Debian netboot initramfs.
pub const DEFAULT_INIT_MARKER: &str = "Starting system log daemon: syslogd, klogd.";

/// Steady-state idle prompt marker printed once the Debian netboot installer settles.
pub const DEFAULT_IDLE_MARKER: &str = "<Continue>";

/// Configuration for a same-machine QEMU WHPX vs `fyrun` boot + idle run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmBootCompareConfig {
    pub kernel: PathBuf,
    pub initrd: PathBuf,
    pub scratch_dir: PathBuf,
    pub memory_mib: usize,
    pub vcpus: u8,
    pub init_marker: String,
    pub idle_marker: String,
    pub boot_timeout_ms: u64,
    pub settle_ms: u64,
    pub idle_window_ms: u64,
}

impl VmBootCompareConfig {
    /// Standard 512 MiB / 2 vCPU configuration matching E001 parameters.
    pub fn standard(kernel: PathBuf, initrd: PathBuf, scratch_dir: PathBuf) -> Self {
        Self {
            kernel,
            initrd,
            scratch_dir,
            memory_mib: 512,
            vcpus: 2,
            init_marker: DEFAULT_INIT_MARKER.to_owned(),
            idle_marker: DEFAULT_IDLE_MARKER.to_owned(),
            boot_timeout_ms: 30_000,
            settle_ms: 1_000,
            idle_window_ms: 5_000,
        }
    }
}

/// Measured cold boot, steady-state idle CPU, and teardown verification for one VMM binary.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VmBootBenchResult {
    pub label: String,
    pub binary: String,
    pub pid: u32,
    pub memory_mib: usize,
    pub vcpus: u8,
    pub init_marker_ms: Option<f64>,
    pub idle_marker_ms: Option<f64>,
    pub boot_cpu: ProcessCpuSample,
    pub idle_window_wall_ms: f64,
    pub idle_delta_kernel_ms: f64,
    pub idle_delta_user_ms: f64,
    pub idle_delta_total_cpu_ms: f64,
    pub idle_cpu_ms_per_sec: f64,
    pub serial_bytes: usize,
    pub confirmed_dead_after_drop: bool,
}

/// Paired same-machine comparison between one or more QEMU WHPX builds and `fyrun`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VmCompareReport {
    pub kernel: String,
    pub initrd: String,
    pub memory_mib: usize,
    pub vcpus: u8,
    pub runs: Vec<VmBootBenchResult>,
}

struct SerialFileGuard {
    path: PathBuf,
}

impl Drop for SerialFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Builds the read-only `qemu-system-x86_64 -accel whpx` command line.
pub fn build_qemu_command(
    qemu_bin: &Path,
    cfg: &VmBootCompareConfig,
    serial_log: &Path,
) -> Command {
    let mut cmd = Command::new(qemu_bin);
    cmd.arg("-accel")
        .arg("whpx")
        .arg("-m")
        .arg(format!("{}M", cfg.memory_mib))
        .arg("-smp")
        .arg(cfg.vcpus.to_string())
        .arg("-kernel")
        .arg(&cfg.kernel)
        .arg("-initrd")
        .arg(&cfg.initrd)
        .arg("-append")
        .arg(LINUX_BENCH_CMDLINE)
        .arg("-nographic")
        .arg("-monitor")
        .arg("none")
        .arg("-serial")
        .arg(format!("file:{}", serial_log.display()))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

/// Builds the read-only `fyrun boot` command line with identical RAM, vCPU, and cmdline.
pub fn build_fyrun_command(
    fyrun_bin: &Path,
    cfg: &VmBootCompareConfig,
    serial_log: &Path,
) -> Command {
    let mut cmd = Command::new(fyrun_bin);
    cmd.arg("boot")
        .arg("--kernel")
        .arg(&cfg.kernel)
        .arg("--initrd")
        .arg(&cfg.initrd)
        .arg("--cmdline")
        .arg(LINUX_BENCH_CMDLINE)
        .arg("--cpus")
        .arg(cfg.vcpus.to_string())
        .arg("--memory-mib")
        .arg(cfg.memory_mib.to_string())
        .arg("--non-interactive")
        .arg("--quiet-serial")
        .arg("--serial-log")
        .arg(serial_log)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

fn read_serial_lossy(path: &Path) -> String {
    match std::fs::read(path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(_) => String::new(),
    }
}

fn wait_pid_dead(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !is_pid_alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    !is_pid_alive(pid)
}

/// Spawns `cmd` under `ManagedChild`, measures boot latency and steady-state idle CPU, and kills cleanly.
pub fn run_single_vm_bench(
    label: &str,
    binary: &Path,
    cmd: &mut Command,
    cfg: &VmBootCompareConfig,
    serial_log: &Path,
) -> Result<VmBootBenchResult, VmmError> {
    if !binary.is_file() {
        return Err(VmmError::Storage(format!(
            "binary not found: {}",
            binary.display()
        )));
    }
    if !cfg.kernel.is_file() || !cfg.initrd.is_file() {
        return Err(VmmError::Storage(format!(
            "kernel/initrd missing: {}, {}",
            cfg.kernel.display(),
            cfg.initrd.display()
        )));
    }
    std::fs::create_dir_all(&cfg.scratch_dir)
        .map_err(|e| VmmError::Storage(format!("create scratch dir: {e}")))?;
    let _ = std::fs::remove_file(serial_log);
    let _serial_guard = SerialFileGuard {
        path: serial_log.to_path_buf(),
    };

    let mut child = ManagedChild::spawn(cmd)?;
    let pid = child.pid();
    let boot_deadline = Instant::now() + Duration::from_millis(cfg.boot_timeout_ms);
    let mut init_marker_ms = None;
    let mut idle_marker_ms = None;

    while Instant::now() < boot_deadline {
        if let Some(status) = child.try_wait()? {
            return Err(VmmError::Device(format!(
                "{label} exited early during boot with status {status}"
            )));
        }
        let text = read_serial_lossy(serial_log);
        let elapsed_ms = child.elapsed().as_secs_f64() * 1000.0;
        if init_marker_ms.is_none() && text.contains(&cfg.init_marker) {
            init_marker_ms = Some(elapsed_ms);
        }
        if idle_marker_ms.is_none() && text.contains(&cfg.idle_marker) {
            idle_marker_ms = Some(elapsed_ms);
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    if idle_marker_ms.is_none() {
        child.terminate_tree();
        drop(child);
        let _ = wait_pid_dead(pid, Duration::from_millis(500));
        return Err(VmmError::Device(format!(
            "{label} timed out after {} ms waiting for marker {:?}",
            cfg.boot_timeout_ms, cfg.idle_marker
        )));
    }

    let boot_cpu = child.sample_cpu()?;
    std::thread::sleep(Duration::from_millis(cfg.settle_ms));

    let c0 = child.sample_cpu()?;
    std::thread::sleep(Duration::from_millis(cfg.idle_window_ms));
    let c1 = child.sample_cpu()?;

    let serial_bytes = std::fs::metadata(serial_log)
        .map(|m| m.len() as usize)
        .unwrap_or(0);

    child.terminate_tree();
    drop(child);
    let confirmed_dead_after_drop = wait_pid_dead(pid, Duration::from_millis(500));
    if !confirmed_dead_after_drop {
        return Err(VmmError::Device(format!(
            "zombie process detected after ManagedChild drop: {label} pid={pid}"
        )));
    }

    let idle_window_wall_ms = (c1.wall_ms - c0.wall_ms).max(1e-6);
    let idle_delta_kernel_ms = (c1.kernel_ms - c0.kernel_ms).max(0.0);
    let idle_delta_user_ms = (c1.user_ms - c0.user_ms).max(0.0);
    let idle_delta_total_cpu_ms = (c1.total_cpu_ms - c0.total_cpu_ms).max(0.0);
    let idle_cpu_ms_per_sec = idle_delta_total_cpu_ms * 1000.0 / idle_window_wall_ms;

    Ok(VmBootBenchResult {
        label: label.to_owned(),
        binary: binary.to_string_lossy().replace('\\', "/"),
        pid,
        memory_mib: cfg.memory_mib,
        vcpus: cfg.vcpus,
        init_marker_ms,
        idle_marker_ms,
        boot_cpu,
        idle_window_wall_ms,
        idle_delta_kernel_ms,
        idle_delta_user_ms,
        idle_delta_total_cpu_ms,
        idle_cpu_ms_per_sec,
        serial_bytes,
        confirmed_dead_after_drop,
    })
}

/// Runs the paired comparison across a list of `(label, is_fyrun, binary_path)` targets.
pub fn run_vm_comparison(
    cfg: &VmBootCompareConfig,
    targets: &[(&str, bool, PathBuf)],
) -> Result<VmCompareReport, VmmError> {
    let mut runs = Vec::with_capacity(targets.len());
    for (idx, (label, is_fyrun, bin)) in targets.iter().enumerate() {
        let serial_log = cfg
            .scratch_dir
            .join(format!("serial_{}_{}.log", idx, std::process::id()));
        let mut cmd = if *is_fyrun {
            build_fyrun_command(bin, cfg, &serial_log)
        } else {
            build_qemu_command(bin, cfg, &serial_log)
        };
        let res = run_single_vm_bench(label, bin, &mut cmd, cfg, &serial_log)?;
        runs.push(res);
    }
    Ok(VmCompareReport {
        kernel: cfg.kernel.to_string_lossy().replace('\\', "/"),
        initrd: cfg.initrd.to_string_lossy().replace('\\', "/"),
        memory_mib: cfg.memory_mib,
        vcpus: cfg.vcpus,
        runs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_builders_preserve_same_machine_parity() {
        let cfg = VmBootCompareConfig::standard(
            PathBuf::from("images/debian-netboot-amd64/linux"),
            PathBuf::from("images/debian-netboot-amd64/initrd.gz"),
            PathBuf::from(".debug/oracle/amd64"),
        );
        let log = PathBuf::from(".debug/oracle/amd64/s.log");
        let q = build_qemu_command(Path::new("qemu-system-x86_64.exe"), &cfg, &log);
        let q_args: Vec<String> = q
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(q_args.windows(2).any(|w| w == ["-accel", "whpx"]));
        assert!(q_args.windows(2).any(|w| w == ["-m", "512M"]));
        assert!(q_args.windows(2).any(|w| w == ["-smp", "2"]));
        assert!(q_args.contains(&LINUX_BENCH_CMDLINE.to_owned()));

        let r = build_fyrun_command(Path::new("fyrun.exe"), &cfg, &log);
        let r_args: Vec<String> = r
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(r_args[0], "boot");
        assert!(r_args.windows(2).any(|w| w == ["--memory-mib", "512"]));
        assert!(r_args.windows(2).any(|w| w == ["--cpus", "2"]));
        assert!(r_args.contains(&LINUX_BENCH_CMDLINE.to_owned()));
    }
}
