//! Live Windows WHP Q35 OVMF boot-to-shell profiler and PCIe enumeration oracle.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use fyrun_devices::pc::{VirtualClock, Window};
use fyrun_machine_x86::{Boot, Machine, PlatformOptions, Topology, X86GuestProfile};
use fyrun_types::{BusAccessResult, Gpa, GuestArch, VmConfig, VmmError};

use super::q35_diff::{
    Q35_ORACLE_SCHEMA_VERSION, Q35_SHELL_BANNER, Q35OracleReport, Q35PciObserved, Q35StorageConfig,
    diff_q35_pci, q35_bus0_observed, q35_phase2_expectations,
};
use super::q35_fixtures::{OracleClock, attach_phase2_devices, run_q35_storage_suite};
use super::q35_vmstate::run_q35_snapshot_bench;
use crate::write_json_report;

const ECAM_BASE: u64 = 0xe000_0000;

/// Configuration for the live Windows WHP Q35 oracle run.
#[derive(Clone, Debug)]
pub struct Q35WhpConfig {
    pub firmware_dir: PathBuf,
    pub report_path: PathBuf,
    pub scratch_dir: PathBuf,
    pub ram_bytes: u64,
    pub boot_timeout: Duration,
    pub snapshot_cycles: usize,
    pub storage: Q35StorageConfig,
}

impl Q35WhpConfig {
    /// Standard Debian 4 MiB OVMF configuration using `FYRUN_OVMF_DIR`.
    pub fn standard(report_path: impl Into<PathBuf>, scratch_dir: impl Into<PathBuf>) -> Self {
        Self {
            firmware_dir: std::env::var_os("FYRUN_OVMF_DIR")
                .map(PathBuf::from)
                .unwrap_or_default(),
            report_path: report_path.into(),
            scratch_dir: scratch_dir.into(),
            ram_bytes: 256 << 20,
            boot_timeout: Duration::from_secs(30),
            snapshot_cycles: 2,
            storage: Q35StorageConfig::default(),
        }
    }
}

fn read_cfg(machine: &Machine, gpa: u64) -> Result<u32, VmmError> {
    let mut buf = [0u8; 4];
    match machine.bus().mmio_read(Gpa(gpa), &mut buf) {
        BusAccessResult::Handled => Ok(u32::from_le_bytes(buf)),
        BusAccessResult::Unmapped => Err(VmmError::Device(format!("PCI config {gpa:#x} unmapped"))),
        BusAccessResult::Fault => Err(VmmError::Device(format!("PCI config {gpa:#x} faulted"))),
    }
}

fn enumerate_live_pci(machine: &Machine) -> Result<Vec<Q35PciObserved>, VmmError> {
    q35_bus0_observed(&mut |slot| {
        let base = ECAM_BASE + (u64::from(slot) << 15);
        let id = read_cfg(machine, base)?;
        if (id & 0xffff) as u16 == 0xffff {
            return Ok(None);
        }
        let cmd = (read_cfg(machine, base + 4)? & 0xffff) as u16;
        let bar_lo = read_cfg(machine, base + 16)? & !0xf;
        let bar_hi = read_cfg(machine, base + 20)?;
        Ok(Some(Q35PciObserved {
            slot,
            vid: (id & 0xffff) as u16,
            did: (id >> 16) as u16,
            bar0_gpa: u64::from(bar_lo) | (u64::from(bar_hi) << 32),
            cmd,
        }))
    })
}

/// Boots Debian 4 MiB OVMF on WHP with all six Q35 PCIe devices, profiles boot/PCI/snapshot/storage,
/// and writes the JSON report to `config.report_path`.
pub fn run_q35_whp_oracle(config: &Q35WhpConfig) -> Result<Q35OracleReport, VmmError> {
    if config.firmware_dir.as_os_str().is_empty() {
        return Err(VmmError::InvalidConfig(
            "set FYRUN_OVMF_DIR to a directory containing OVMF_CODE_4M.fd and OVMF_VARS_4M.fd"
                .into(),
        ));
    }
    let code_path = config.firmware_dir.join("OVMF_CODE_4M.fd");
    let vars_path = config.firmware_dir.join("OVMF_VARS_4M.fd");
    let code = fs::read(&code_path)
        .map_err(|e| VmmError::InvalidConfig(format!("read {}: {e}", code_path.display())))?;
    let vars = fs::read(&vars_path)
        .map_err(|e| VmmError::InvalidConfig(format!("read {}: {e}", vars_path.display())))?;
    if code.len() + vars.len() != 4 << 20 {
        return Err(VmmError::InvalidConfig(format!(
            "OVMF CODE+VARS must total 4 MiB, got {}",
            code.len() + vars.len()
        )));
    }
    let topology = Topology::new(
        X86GuestProfile::LinuxGpu.blueprint(1)?,
        config.ram_bytes,
        None,
    )?;
    let vm_config = VmConfig {
        arch: GuestArch::X86_64,
        vcpu_count: 1,
        enable_x2apic: false,
        intercept_msr_gp: true,
        cpuid_policy: vec![],
    };
    let window = Window {
        base: 1 << 32,
        size: (1 << 46) - (1 << 32),
    };
    let oracle_clock = Arc::new(OracleClock::new());
    let clock: Arc<dyn VirtualClock> = oracle_clock.clone();
    let options = PlatformOptions {
        clock,
        mmio64: Some(window),
        ..Default::default()
    };
    let mut machine = Machine::whp_with_platform(
        topology,
        vm_config,
        Boot::Ovmf {
            code: &code,
            vars: &vars,
        },
        options,
    )?;
    attach_phase2_devices(&mut machine)?;
    let com = machine
        .take_com1()
        .ok_or_else(|| VmmError::Device("Q35 COM1 console unavailable".into()))?;
    let debug = machine.take_debugcon();
    let start = Instant::now();
    machine.resume()?;
    let mut log: Vec<u8> = Vec::new();
    let mut boot_ms: Option<f64> = None;
    while start.elapsed() < config.boot_timeout {
        std::thread::sleep(Duration::from_millis(20));
        log.extend(com.try_iter());
        if let Some(rx) = &debug {
            log.extend(rx.try_iter());
        }
        let text = String::from_utf8_lossy(&log);
        if text.contains(Q35_SHELL_BANNER) {
            boot_ms = Some(start.elapsed().as_secs_f64() * 1000.0);
            break;
        }
        if text.contains("Exception Type") || machine.is_stopped() {
            break;
        }
    }
    let stop = machine.pause();
    log.extend(com.try_iter());
    if let Some(rx) = &debug {
        log.extend(rx.try_iter());
    }
    stop?;
    let Some(boot_to_shell_ms) = boot_ms else {
        let tail_start = log.len().saturating_sub(400);
        let tail = String::from_utf8_lossy(&log[tail_start..]).replace('\r', "");
        return Err(VmmError::Device(format!(
            "Q35 WHP OVMF boot did not reach '{Q35_SHELL_BANNER}' within {:?}: {tail}",
            config.boot_timeout
        )));
    };
    let expectations = q35_phase2_expectations();
    let observed = enumerate_live_pci(&machine)?;
    let pci_diff = diff_q35_pci(&expectations, &observed);
    oracle_clock.freeze();
    let snapshot =
        run_q35_snapshot_bench(&mut machine, config.snapshot_cycles, "whp-x86_64", true)?;
    machine.close()?;
    let storage = run_q35_storage_suite(&config.scratch_dir, &config.storage)?;
    let report = Q35OracleReport {
        schema_version: Q35_ORACLE_SCHEMA_VERSION,
        platform: "windows-x86_64-whp".into(),
        boot_to_shell_ms: Some(boot_to_shell_ms),
        pci_diff,
        storage,
        snapshot: Some(snapshot),
    };
    write_json_report(&config.report_path, &report)?;
    Ok(report)
}
