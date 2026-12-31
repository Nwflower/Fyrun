//! Dual-oracle verification harness:
//! 1. Correctness differential checker against external QEMU references.
//! 2. Multi-dimensional performance profiler for amd64 WHP/KVM and arm64 DBT.
//! 3. RAII process-tree isolation (`process`) guaranteeing zero zombie processes.

pub mod x86;
pub use x86 as amd64;
pub mod arm64;
pub mod process;
pub mod quiet_window;
pub mod soak;

use std::path::Path;

use serde::{Deserialize, Serialize};
use vmm_contracts::VmmError;

/// Serializes any oracle evidence report to formatted JSON under `.debug/` or a test temp path.
pub fn write_json_report<T: Serialize>(path: &Path, report: &T) -> Result<(), VmmError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| VmmError::Storage(format!("create_dir_all {}: {e}", parent.display())))?;
    }
    let body = serde_json::to_string_pretty(report)
        .map_err(|e| VmmError::Device(format!("serialize oracle report: {e}")))?;
    std::fs::write(path, body)
        .map_err(|e| VmmError::Storage(format!("write {}: {e}", path.display())))
}

/// Summary statistics over a non-empty latency or metric sample series.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SampleSummary {
    pub count: usize,
    pub min: f64,
    pub mean: f64,
    pub p50: f64,
    pub p95: f64,
    pub p99: f64,
    pub max: f64,
}

impl SampleSummary {
    /// Computes deterministic nearest-rank percentiles over finite samples.
    pub fn from_samples(samples: &[f64]) -> Option<Self> {
        let mut sorted: Vec<f64> = samples.iter().copied().filter(|v| v.is_finite()).collect();
        if sorted.is_empty() {
            return None;
        }
        sorted.sort_by(|a, b| a.total_cmp(b));
        let count = sorted.len();
        let sum: f64 = sorted.iter().sum();
        Some(Self {
            count,
            min: sorted[0],
            mean: sum / (count as f64),
            p50: percentile_sorted(&sorted, 50.0),
            p95: percentile_sorted(&sorted, 95.0),
            p99: percentile_sorted(&sorted, 99.0),
            max: sorted[count - 1],
        })
    }
}

fn percentile_sorted(sorted: &[f64], pct: f64) -> f64 {
    let last = sorted.len().saturating_sub(1);
    let rank = ((pct / 100.0) * (last as f64)).ceil() as usize;
    sorted[rank.min(last)]
}

/// Standardized amd64 virtualization performance snapshot.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Amd64PerfReport {
    pub frame_p50_ms: f64,
    pub frame_p95_ms: f64,
    pub frame_p99_ms: f64,
    pub idle_cpu_ms_per_sec: f64,
    pub vm_exits_per_sec: u64,
    pub io_4k_rand_read_iops: f64,
}

/// Standardized arm64 -> amd64 DBT efficiency snapshot.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Arm64DbtPerfReport {
    pub speedup_vs_tcg: f64,
    pub host_cycles_per_guest_insn: f64,
    pub dynamic_expansion_ratio: f64,
    pub jit_compile_time_share: f64,
    pub pauth_null: bool,
}

impl Arm64DbtPerfReport {
    /// Computes effective cycles per guest instruction from expansion ratio and host IPC.
    pub fn cycles_per_guest_insn(expansion_ratio: f64, host_ipc: f64) -> Option<f64> {
        if host_ipc <= 0.0 || !host_ipc.is_finite() || !expansion_ratio.is_finite() {
            return None;
        }
        Some(expansion_ratio / host_ipc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_ipc_beats_lower_expansion_ratio() {
        let jit_a = Arm64DbtPerfReport::cycles_per_guest_insn(4.0, 1.0).expect("valid");
        let jit_b = Arm64DbtPerfReport::cycles_per_guest_insn(6.0, 3.0).expect("valid");
        assert!(jit_b < jit_a);
    }

    #[test]
    fn sample_summary_computes_percentiles() {
        let vals: Vec<f64> = (1..=100).map(|v| v as f64).collect();
        let summary = SampleSummary::from_samples(&vals).expect("non-empty");
        assert_eq!(summary.count, 100);
        assert_eq!(summary.min, 1.0);
        assert_eq!(summary.max, 100.0);
        assert!((summary.p50 - 51.0).abs() <= 1.0);
        assert!((summary.p95 - 96.0).abs() <= 1.0);
        assert!((summary.p99 - 100.0).abs() <= 1.0);
    }
}
