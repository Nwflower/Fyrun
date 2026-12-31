//! Pure-Rust Q35 multi-dimensional oracle: PCIe enumeration parity, 4K storage
//! latency/IOPS micro-oracle, and transactional VMState save/restore benchmark.

use std::time::Instant;

use super::q35_fixtures::{XorShift64, fill_block};
use serde::{Deserialize, Serialize};
use vmm_contracts::{BlockBackend, VmmError};

use crate::SampleSummary;

/// Schema version for the Q35 oracle JSON evidence bundle.
pub const Q35_ORACLE_SCHEMA_VERSION: u32 = 1;
/// Firmware banner marking the Debian OVMF interactive shell.
pub const Q35_SHELL_BANNER: &str = "UEFI Interactive Shell v2.2";
/// NVMe / storage oracle block granularity in bytes.
pub const Q35_BLOCK_SIZE: usize = 4096;

/// Expected PCIe function identity and BAR0 aperture size for the Q35 topology.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Q35PciExpectation {
    pub slot: u8,
    pub vid: u16,
    pub did: u16,
    pub bar0_size: u64,
}

/// Live PCIe function configuration observed through ECAM.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Q35PciObserved {
    pub slot: u8,
    pub vid: u16,
    pub did: u16,
    pub bar0_gpa: u64,
    pub cmd: u16,
}

/// One itemized parity failure; mismatches are never silently dropped.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Q35PciMismatch {
    pub slot: u8,
    pub check: String,
    pub expected: String,
    pub observed: String,
}

/// Itemized PCIe enumeration differential result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Q35PciDiffResult {
    pub passed: bool,
    pub checked: usize,
    pub mismatches: Vec<Q35PciMismatch>,
}

/// Configuration for the deterministic 4K random read/write/flush micro-oracle.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Q35StorageConfig {
    pub image_size_bytes: u64,
    pub ops: usize,
    pub flush_ops: usize,
    pub seed: u64,
}

impl Default for Q35StorageConfig {
    fn default() -> Self {
        Self {
            image_size_bytes: 1 << 20,
            ops: 64,
            flush_ops: 1,
            seed: 0x5245_494d_5356_4d4d,
        }
    }
}

/// 4K storage latency, IOPS, flush, and byte-for-byte integrity measurement.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Q35StorageBench {
    pub backend: String,
    pub block_size: usize,
    pub ops: usize,
    pub read_iops: f64,
    pub write_iops: f64,
    pub read_latency_us: SampleSummary,
    pub write_latency_us: SampleSummary,
    pub flush_latency_us: SampleSummary,
    pub integrity_ok: bool,
    pub integrity_mismatches: u64,
    /// True when a fresh reopen after Flush reproduces every image byte of the mirror.
    pub reopen_ok: bool,
    pub reopen_mismatches: u64,
}

/// Transactional VMState save/restore latency and determinism measurement.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Q35SnapshotBench {
    pub hypervisor: String,
    pub cycles: usize,
    pub snapshot_bytes: usize,
    pub save_ms: SampleSummary,
    pub restore_ms: SampleSummary,
    /// Exact byte-for-byte equality of every post-restore `save2` against `save1`.
    pub deterministic: bool,
    /// Maximum differing byte count observed between `save1` and `save2` in any cycle.
    pub mismatched_bytes: usize,
    pub first_mismatch_offset: Option<usize>,
    pub last_mismatch_offset: Option<usize>,
    /// Exact field labels whose bytes differed (only live-WHP timer fields are permitted).
    pub drift_fields: Vec<String>,
}

/// Unified Q35 oracle evidence bundle written via `write_json_report`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Q35OracleReport {
    pub schema_version: u32,
    pub platform: String,
    pub boot_to_shell_ms: Option<f64>,
    pub pci_diff: Q35PciDiffResult,
    pub storage: Vec<Q35StorageBench>,
    pub snapshot: Option<Q35SnapshotBench>,
}

/// Six-device Q35 topology: VirtIO-Net, xHCI, VirtIO-Blk, dual VirtIO-Sound, NVMe.
pub fn q35_phase2_expectations() -> Vec<Q35PciExpectation> {
    [
        (0x03, 0x1af4, 0x1041, 0x8000),
        (0x05, 0x1b36, 0x000d, 0x4000),
        (0x06, 0x1af4, 0x1042, 0x8000),
        (0x07, 0x1af4, 0x1059, 0x8000),
        (0x08, 0x1af4, 0x1059, 0x8000),
        (0x0a, 0x1b36, 0x0010, 0x4000),
    ]
    .into_iter()
    .map(|(slot, vid, did, bar0_size)| Q35PciExpectation {
        slot,
        vid,
        did,
        bar0_size,
    })
    .collect()
}

fn mismatch(slot: u8, check: &str, expected: String, observed: String) -> Q35PciMismatch {
    Q35PciMismatch {
        slot,
        check: check.to_owned(),
        expected,
        observed,
    }
}

/// Registered Q35 platform functions excluded from the six-device parity diff:
/// `00:00.0` host bridge, `00:01.0` root port, and `00:1f.0` ICH9 LPC.
pub const Q35_PLATFORM_SLOTS: [u8; 3] = [0x00, 0x01, 0x1f];

/// Scans all 32 bus-0 function-0 slots, skipping absent and registered platform functions.
pub fn q35_bus0_observed(
    probe: &mut dyn FnMut(u8) -> Result<Option<Q35PciObserved>, VmmError>,
) -> Result<Vec<Q35PciObserved>, VmmError> {
    let mut observed = Vec::new();
    for slot in 0u8..=0x1f {
        if let Some(obs) = probe(slot)? {
            if obs.vid == 0xffff || Q35_PLATFORM_SLOTS.contains(&slot) {
                continue;
            }
            observed.push(obs);
        }
    }
    Ok(observed)
}

/// Compares live PCIe function state against the expected Q35 topology.
pub fn diff_q35_pci(
    expected: &[Q35PciExpectation],
    observed: &[Q35PciObserved],
) -> Q35PciDiffResult {
    let mut mismatches = Vec::new();
    let mut ranges: Vec<(u8, u64, u64)> = Vec::new();
    let mut duplicate_reported: Vec<u8> = Vec::new();
    for obs in observed {
        let count = observed.iter().filter(|o| o.slot == obs.slot).count();
        if count > 1 && !duplicate_reported.contains(&obs.slot) {
            duplicate_reported.push(obs.slot);
            mismatches.push(mismatch(
                obs.slot,
                "duplicate_slot",
                "1 function per slot".into(),
                format!("{count} functions"),
            ));
        }
    }
    for exp in expected {
        let Some(obs) = observed.iter().find(|o| o.slot == exp.slot) else {
            mismatches.push(mismatch(
                exp.slot,
                "presence",
                format!("{:04x}:{:04x}", exp.vid, exp.did),
                "absent".into(),
            ));
            continue;
        };
        if obs.vid != exp.vid || obs.did != exp.did {
            mismatches.push(mismatch(
                exp.slot,
                "identity",
                format!("{:04x}:{:04x}", exp.vid, exp.did),
                format!("{:04x}:{:04x}", obs.vid, obs.did),
            ));
        }
        if obs.cmd & 6 != 6 {
            mismatches.push(mismatch(
                exp.slot,
                "cmd_mse_bme",
                "cmd & 0x6 == 0x6".into(),
                format!("cmd={:#06x}", obs.cmd),
            ));
        }
        if exp.bar0_size == 0 || !exp.bar0_size.is_power_of_two() {
            mismatches.push(mismatch(
                exp.slot,
                "bar0_size_invalid",
                "non-zero power of two".into(),
                format!("{:#x}", exp.bar0_size),
            ));
            continue;
        }
        if obs.bar0_gpa == 0 {
            mismatches.push(mismatch(
                exp.slot,
                "bar0_nonzero",
                format!("non-zero aligned to {:#x}", exp.bar0_size),
                "0x0".into(),
            ));
            continue;
        }
        let Some(end) = obs.bar0_gpa.checked_add(exp.bar0_size) else {
            mismatches.push(mismatch(
                exp.slot,
                "bar0_overflow",
                "base + size without u64 overflow".into(),
                format!("{:#x}+{:#x}", obs.bar0_gpa, exp.bar0_size),
            ));
            continue;
        };
        if !obs.bar0_gpa.is_multiple_of(exp.bar0_size) {
            mismatches.push(mismatch(
                exp.slot,
                "bar0_alignment",
                format!("multiple of {:#x}", exp.bar0_size),
                format!("{:#x}", obs.bar0_gpa),
            ));
        }
        ranges.push((exp.slot, obs.bar0_gpa, end));
    }
    for obs in observed {
        if !expected.iter().any(|e| e.slot == obs.slot) {
            mismatches.push(mismatch(
                obs.slot,
                "unexpected_device",
                "no function".into(),
                format!("{:04x}:{:04x}", obs.vid, obs.did),
            ));
        }
    }
    for i in 0..ranges.len() {
        for j in (i + 1)..ranges.len() {
            let (sa, ba, ea) = ranges[i];
            let (sb, bb, eb) = ranges[j];
            if ba < eb && bb < ea {
                mismatches.push(mismatch(
                    sa,
                    "bar_overlap",
                    format!("disjoint from 00:{sb:02x}.0 [{bb:#x},{eb:#x})"),
                    format!("[{ba:#x},{ea:#x})"),
                ));
            }
        }
    }
    Q35PciDiffResult {
        passed: mismatches.is_empty(),
        checked: expected.len(),
        mismatches,
    }
}

fn elapsed_us(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1_000_000.0
}

fn summarize(name: &str, samples: &[f64]) -> Result<SampleSummary, VmmError> {
    SampleSummary::from_samples(samples)
        .ok_or_else(|| VmmError::Storage(format!("{name}: empty latency samples")))
}

/// Runs seeded 4K writes/flush, drops the backend, reopens, then benchmarks reads and integrity.
pub fn run_q35_storage_bench(
    open: &mut dyn FnMut() -> Result<Box<dyn BlockBackend>, VmmError>,
    reopen: &mut dyn FnMut() -> Result<Box<dyn BlockBackend>, VmmError>,
    backend_name: &str,
    cfg: &Q35StorageConfig,
) -> Result<Q35StorageBench, VmmError> {
    let block = Q35_BLOCK_SIZE as u64;
    if cfg.ops == 0
        || cfg.flush_ops == 0
        || cfg.image_size_bytes < block
        || !cfg.image_size_bytes.is_multiple_of(block)
    {
        return Err(VmmError::InvalidConfig(
            "invalid Q35 storage oracle config".into(),
        ));
    }
    let backend = open()?;
    if backend.caps().capacity_bytes < cfg.image_size_bytes {
        return Err(VmmError::InvalidConfig(format!(
            "backend {backend_name} capacity {} < image_size_bytes {}",
            backend.caps().capacity_bytes,
            cfg.image_size_bytes
        )));
    }
    let blocks = (cfg.image_size_bytes / block) as usize;
    let mut mirror = vec![0u8; cfg.image_size_bytes as usize];
    let mut write_samples = Vec::with_capacity(cfg.ops);
    let mut read_samples = Vec::with_capacity(cfg.ops);
    let mut flush_samples = Vec::with_capacity(cfg.flush_ops);
    let mut buf = vec![0u8; Q35_BLOCK_SIZE];
    let mut write_rng = XorShift64::new(cfg.seed);
    let write_start = Instant::now();
    for iter in 0..cfg.ops {
        let index = (write_rng.next() % blocks as u64) as usize;
        fill_block(&mut buf, cfg.seed ^ (iter as u64));
        let offset = (index * Q35_BLOCK_SIZE) as u64;
        let t0 = Instant::now();
        backend.write_at(offset, &buf)?;
        write_samples.push(elapsed_us(t0));
        mirror[index * Q35_BLOCK_SIZE..(index + 1) * Q35_BLOCK_SIZE].copy_from_slice(&buf);
    }
    let write_wall_s = write_start.elapsed().as_secs_f64();
    for _ in 0..cfg.flush_ops {
        let t0 = Instant::now();
        backend.flush()?;
        flush_samples.push(elapsed_us(t0));
    }
    drop(backend);
    let reopened = reopen()?;
    let mut read_rng = XorShift64::new(cfg.seed.rotate_left(23) ^ 0x0f0f_f0f0_5555_aaaa);
    let mut read_buf = vec![0u8; Q35_BLOCK_SIZE];
    let mut mismatches = 0u64;
    let read_start = Instant::now();
    for _ in 0..cfg.ops {
        let index = (read_rng.next() % blocks as u64) as usize;
        let offset = (index * Q35_BLOCK_SIZE) as u64;
        let t0 = Instant::now();
        reopened.read_at(offset, &mut read_buf)?;
        read_samples.push(elapsed_us(t0));
        if read_buf.as_slice() != &mirror[index * Q35_BLOCK_SIZE..(index + 1) * Q35_BLOCK_SIZE] {
            mismatches += 1;
        }
    }
    let read_wall_s = read_start.elapsed().as_secs_f64();
    let mut reopen_mismatches = 0u64;
    let mut verify_buf = vec![0u8; Q35_BLOCK_SIZE];
    for index in 0..blocks {
        let offset = (index * Q35_BLOCK_SIZE) as u64;
        reopened.read_at(offset, &mut verify_buf)?;
        if verify_buf.as_slice() != &mirror[index * Q35_BLOCK_SIZE..(index + 1) * Q35_BLOCK_SIZE] {
            reopen_mismatches += 1;
        }
    }
    drop(reopened);
    Ok(Q35StorageBench {
        backend: backend_name.to_owned(),
        block_size: Q35_BLOCK_SIZE,
        ops: cfg.ops,
        read_iops: cfg.ops as f64 / read_wall_s.max(1e-9),
        write_iops: cfg.ops as f64 / write_wall_s.max(1e-9),
        read_latency_us: summarize("read", &read_samples)?,
        write_latency_us: summarize("write", &write_samples)?,
        flush_latency_us: summarize("flush", &flush_samples)?,
        integrity_ok: mismatches + reopen_mismatches == 0,
        integrity_mismatches: mismatches + reopen_mismatches,
        reopen_ok: reopen_mismatches == 0,
        reopen_mismatches,
    })
}
