//! x86 WHPX/KVM and `reims-vgpu` profiling harness.

pub mod io_bench;
pub mod live_io_bench;
pub mod live_io_report;
pub mod q35_diff;
mod q35_fixtures;
mod q35_vmstate;
mod q35_vmstate_parse;
#[cfg(all(windows, target_arch = "x86_64"))]
pub mod q35_whp;
pub mod qemu_bench;
pub mod reims_log;
pub mod whp_bench;
#[cfg(all(windows, target_arch = "x86_64"))]
mod whp_probe;
#[cfg(all(windows, target_arch = "x86_64"))]
mod whp_win;

use serde::{Deserialize, Serialize};

pub use io_bench::{IoBenchConfig, IoBenchReport, IoWorkloadMetric, run_io_benchmark};
pub use live_io_bench::{LiveIoConfig, run_live_io_bench};
pub use live_io_report::{LiveIoComparison, LiveIoReport, LiveIoRow, Verdict};
pub use q35_diff::{
    Q35_BLOCK_SIZE, Q35_ORACLE_SCHEMA_VERSION, Q35_PLATFORM_SLOTS, Q35_SHELL_BANNER,
    Q35OracleReport, Q35PciDiffResult, Q35PciExpectation, Q35PciMismatch, Q35PciObserved,
    Q35SnapshotBench, Q35StorageBench, Q35StorageConfig, diff_q35_pci, q35_bus0_observed,
    q35_phase2_expectations, run_q35_storage_bench,
};
pub use q35_fixtures::{OracleClock, OwnedTempDir, attach_phase2_devices, run_q35_storage_suite};
pub use q35_vmstate::{
    Q35SnapshotComparison, Q35SnapshotSpan, compare_q35_snapshots, q35_snapshot_spans,
    run_q35_snapshot_bench,
};
#[cfg(all(windows, target_arch = "x86_64"))]
pub use q35_whp::{Q35WhpConfig, run_q35_whp_oracle};
pub use qemu_bench::{
    DEFAULT_IDLE_MARKER, DEFAULT_INIT_MARKER, LINUX_BENCH_CMDLINE, VmBootBenchResult,
    VmBootCompareConfig, VmCompareReport, build_fyrun_command, build_qemu_command,
    run_single_vm_bench, run_vm_comparison,
};
pub use reims_log::{
    CompletedHandlerMetrics, DegradationMetrics, FrameDiagMetrics, ReimsLogReport,
    ReimsLogSuiteReport, parse_completed_handlers_line, parse_degradation_line, parse_frames_line,
    parse_reims_log_file, parse_reims_log_str, parse_reims_log_suite,
};
pub use whp_bench::{
    DoorbellProbe, TscDeadlineProbe, VmExitClassMetric, WhpBenchReport, WhpCapabilitiesReport,
    WhpOptionalExports, decode_feature_bits, format_hr, run_whp_benchmark,
};

/// Unified E001 empirical baseline snapshot saved to `.debug/oracle/amd64/e001_raw.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Amd64BaselineSnapshot {
    pub schema_version: u32,
    pub whp: WhpBenchReport,
    pub io: IoBenchReport,
    pub reims_logs: ReimsLogSuiteReport,
    pub vm_compare: VmCompareReport,
}
