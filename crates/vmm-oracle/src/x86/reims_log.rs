//! Structured parser for real `reims-vgpu` and QEMU WHPX session logs (`qemu*.log`).
//!
//! Extracts `rt-diag frames:`, `rt-diag completed handlers`, `degradation counts:`,
//! `WHPX:` warnings, and `no pre-fault` diagnostics into typed JSON-serializable reports.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use vmm_contracts::VmmError;

/// Parsed `reims-vgpu: rt-diag frames:` line.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FrameDiagMetrics {
    pub presented_after_first: u64,
    pub over_copies_mean: f64,
    pub over_copies_worst: u64,
    pub over_import_mean: f64,
    pub over_import_worst: u64,
    pub bytes_mean: u64,
    pub bytes_worst: u64,
    pub submissions_mean: f64,
    pub submissions_worst: u64,
    pub over_copy_buckets: [u64; 4],
}

/// Parsed `reims-vgpu: rt-diag completed handlers` line.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CompletedHandlerMetrics {
    pub run: u64,
    pub p50_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
    pub over_1ms: u64,
    pub over_16ms: u64,
}

/// Key counters extracted from the final cumulative `reims-vgpu: degradation counts:` line.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DegradationMetrics {
    pub no_copy_buffers: u64,
    pub rt_imports: u64,
    pub rt_imports_pointer: u64,
    pub rt_imports_copied: u64,
    pub rt_imports_copied_ratio: f64,
    pub rt_over_copies: u64,
    pub rt_over_copies_host_memory: u64,
    pub rt_over_copies_pitch: u64,
    pub rt_over_copy_bytes: u64,
    pub rt_presents: u64,
    pub pool_take_waits: u64,
    pub pool_take_wait_ns: u64,
    pub pool_take_wait_max_ns: u64,
    pub pipeline_create_replies: u64,
    pub pipeline_create_replies_over_16ms: u64,
    pub pipeline_create_reply_ns: u64,
    pub pipeline_create_reply_max_ns: u64,
    pub rt_surface_pages_answers: u64,
    pub rt_surface_pages_answer_ns: u64,
    pub rt_surface_pages_answer_max_ns: u64,
    pub rt_copied_sync_cpu_ns: u64,
    pub rt_refused_vulkan: u64,
    pub raw_counts: BTreeMap<String, u64>,
}

/// Structured summary of one `reims-vgpu` / QEMU WHPX log file.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ReimsLogReport {
    pub source: String,
    pub started_at: Option<String>,
    pub whpx_warnings: Vec<String>,
    pub no_prefault_warnings: Vec<String>,
    pub frames: Option<FrameDiagMetrics>,
    pub completed_handlers: Option<CompletedHandlerMetrics>,
    pub degradation_snapshots: usize,
    pub degradation: DegradationMetrics,
}

/// Aggregate summary across multiple `qemu*.log` sessions.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ReimsLogSuiteReport {
    pub logs: Vec<ReimsLogReport>,
    pub total_presents: u64,
    pub total_no_copy_buffers: u64,
    pub total_rt_imports: u64,
    pub total_rt_imports_pointer: u64,
    pub total_rt_imports_copied: u64,
    pub aggregate_copied_ratio: f64,
    pub total_rt_over_copies: u64,
    pub total_rt_over_copy_bytes: u64,
    pub total_pool_take_waits: u64,
    pub total_pipeline_create_replies: u64,
    pub total_rt_surface_pages_answers: u64,
    pub total_rt_copied_sync_cpu_ns: u64,
}

fn parse_after<'a>(text: &'a str, marker: &str) -> Option<&'a str> {
    let idx = text.find(marker)?;
    Some(text[idx + marker.len()..].trim_start())
}

fn first_u64(s: &str) -> Option<u64> {
    let tok = s
        .split(|c: char| !c.is_ascii_digit())
        .find(|t| !t.is_empty())?;
    tok.parse().ok()
}

fn first_f64(s: &str) -> Option<f64> {
    let tok = s
        .split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .find(|t| !t.is_empty())?;
    tok.parse().ok()
}

fn parse_pair_f64_u64(s: &str) -> Option<(f64, u64)> {
    let mean_part = parse_after(s, "mean ")?;
    let mean = first_f64(mean_part)?;
    let worst_part = parse_after(mean_part, "worst ")?;
    let worst = first_u64(worst_part)?;
    Some((mean, worst))
}

/// Parses one `reims-vgpu: rt-diag frames: ...` line.
pub fn parse_frames_line(line: &str) -> Option<FrameDiagMetrics> {
    let rest = parse_after(line, "rt-diag frames:")?;
    let presented_after_first = first_u64(rest)?;

    let oc_part = parse_after(rest, "over-copies a frame")?;
    let (over_copies_mean, over_copies_worst) = parse_pair_f64_u64(oc_part)?;

    let imp_part = parse_after(rest, "over an import")?;
    let (over_import_mean, over_import_worst) = parse_pair_f64_u64(imp_part)?;

    let bytes_part = parse_after(rest, "bytes ")?;
    let bytes_mean = first_u64(parse_after(bytes_part, "mean ")?)?;
    let bytes_worst = first_u64(parse_after(bytes_part, "worst ")?)?;

    let sub_part = parse_after(rest, "submissions ")?;
    let (submissions_mean, submissions_worst) = parse_pair_f64_u64(sub_part)?;

    let mut buckets = [0u64; 4];
    if let Some(b_start) = rest.find('[')
        && let Some(b_end) = rest[b_start + 1..].find(']')
    {
        let inner = &rest[b_start + 1..b_start + 1 + b_end];
        for (slot, item) in buckets.iter_mut().zip(inner.split(',')) {
            if let Ok(v) = item.trim().parse::<u64>() {
                *slot = v;
            }
        }
    }

    Some(FrameDiagMetrics {
        presented_after_first,
        over_copies_mean,
        over_copies_worst,
        over_import_mean,
        over_import_worst,
        bytes_mean,
        bytes_worst,
        submissions_mean,
        submissions_worst,
        over_copy_buckets: buckets,
    })
}

/// Parses one `reims-vgpu: rt-diag completed handlers ...` line.
pub fn parse_completed_handlers_line(line: &str) -> Option<CompletedHandlerMetrics> {
    let rest = parse_after(line, "rt-diag completed handlers")?;
    let body = parse_after(rest, ":")?;
    let run = first_u64(body)?;
    let p50_ms = first_f64(parse_after(body, "p50 ")?)?;
    let p99_ms = first_f64(parse_after(body, "p99 ")?)?;
    let max_ms = first_f64(parse_after(body, "max ")?)?;
    let over_1ms = first_u64(parse_after(body, "over 1 ms ")?)?;
    let over_16ms = first_u64(parse_after(body, "over 16 ms ")?)?;
    Some(CompletedHandlerMetrics {
        run,
        p50_ms,
        p99_ms,
        max_ms,
        over_1ms,
        over_16ms,
    })
}

/// Parses one `reims-vgpu: degradation counts: ...` line into typed counters and full map.
pub fn parse_degradation_line(line: &str) -> Option<DegradationMetrics> {
    let rest = parse_after(line, "degradation counts:")?;
    let mut raw = BTreeMap::new();
    for entry in rest.split(',') {
        let mut parts = entry.split_whitespace();
        if let (Some(key), Some(val_s)) = (parts.next(), parts.next())
            && let Ok(val) = val_s.parse::<u64>()
        {
            raw.insert(key.to_owned(), val);
        }
    }
    let get = |k: &str| raw.get(k).copied().unwrap_or(0);
    let rt_imports = get("rt-imports");
    let rt_imports_copied = get("rt-imports-copied");
    let rt_imports_copied_ratio = if rt_imports > 0 {
        (rt_imports_copied as f64) / (rt_imports as f64)
    } else {
        0.0
    };
    Some(DegradationMetrics {
        no_copy_buffers: get("no-copy-buffers"),
        rt_imports,
        rt_imports_pointer: get("rt-imports-pointer"),
        rt_imports_copied,
        rt_imports_copied_ratio,
        rt_over_copies: get("rt-over-copies"),
        rt_over_copies_host_memory: get("rt-over-copies-host-memory"),
        rt_over_copies_pitch: get("rt-over-copies-pitch"),
        rt_over_copy_bytes: get("rt-over-copy-bytes"),
        rt_presents: get("rt-presents"),
        pool_take_waits: get("pool-take-waits"),
        pool_take_wait_ns: get("pool-take-wait-ns"),
        pool_take_wait_max_ns: get("pool-take-wait-max-ns"),
        pipeline_create_replies: get("pipeline-create-replies"),
        pipeline_create_replies_over_16ms: get("pipeline-create-replies-over-16ms"),
        pipeline_create_reply_ns: get("pipeline-create-reply-ns"),
        pipeline_create_reply_max_ns: get("pipeline-create-reply-max-ns"),
        rt_surface_pages_answers: get("rt-surface-pages-answers"),
        rt_surface_pages_answer_ns: get("rt-surface-pages-answer-ns"),
        rt_surface_pages_answer_max_ns: get("rt-surface-pages-answer-max-ns"),
        rt_copied_sync_cpu_ns: get("rt-copied-sync-cpu-ns"),
        rt_refused_vulkan: get("rt-refused-vulkan"),
        raw_counts: raw,
    })
}

/// Parses an entire `qemu*.log` text buffer into a structured `ReimsLogReport`.
pub fn parse_reims_log_str(source: &str, content: &str) -> ReimsLogReport {
    let mut report = ReimsLogReport {
        source: source.to_owned(),
        ..ReimsLogReport::default()
    };
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if report.started_at.is_none() && line.contains("started macos-") {
            report.started_at = Some(line.to_owned());
        }
        if line.contains("WHPX:") {
            report.whpx_warnings.push(line.to_owned());
        }
        if line.contains("no pre-fault") {
            report.no_prefault_warnings.push(line.to_owned());
        }
        if let Some(frames) = parse_frames_line(line) {
            report.frames = Some(frames);
        }
        if let Some(handlers) = parse_completed_handlers_line(line) {
            report.completed_handlers = Some(handlers);
        }
        if let Some(deg) = parse_degradation_line(line) {
            report.degradation_snapshots += 1;
            report.degradation = deg;
        }
    }
    report
}

/// Reads and parses a single `qemu*.log` file (read-only).
pub fn parse_reims_log_file(path: &Path) -> Result<ReimsLogReport, VmmError> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| VmmError::Storage(format!("read {}: {e}", path.display())))?;
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().replace('\\', "/"));
    Ok(parse_reims_log_str(&name, &text))
}

/// Parses all standard `qemu.log`, `qemu.1.log`..`qemu.4.log` files present in `dir`.
pub fn parse_reims_log_suite(dir: &Path) -> Result<ReimsLogSuiteReport, VmmError> {
    let candidates = [
        "qemu.log",
        "qemu.1.log",
        "qemu.2.log",
        "qemu.3.log",
        "qemu.4.log",
    ];
    let mut logs = Vec::new();
    for file in candidates {
        let path = dir.join(file);
        if path.is_file() {
            logs.push(parse_reims_log_file(&path)?);
        }
    }
    if logs.is_empty() {
        return Err(VmmError::Storage(format!(
            "no qemu*.log files found in {}",
            dir.display()
        )));
    }

    let mut suite = ReimsLogSuiteReport {
        logs,
        ..ReimsLogSuiteReport::default()
    };
    for log in &suite.logs {
        let d = &log.degradation;
        suite.total_presents += d.rt_presents;
        suite.total_no_copy_buffers += d.no_copy_buffers;
        suite.total_rt_imports += d.rt_imports;
        suite.total_rt_imports_pointer += d.rt_imports_pointer;
        suite.total_rt_imports_copied += d.rt_imports_copied;
        suite.total_rt_over_copies += d.rt_over_copies;
        suite.total_rt_over_copy_bytes += d.rt_over_copy_bytes;
        suite.total_pool_take_waits += d.pool_take_waits;
        suite.total_pipeline_create_replies += d.pipeline_create_replies;
        suite.total_rt_surface_pages_answers += d.rt_surface_pages_answers;
        suite.total_rt_copied_sync_cpu_ns += d.rt_copied_sync_cpu_ns;
    }
    suite.aggregate_copied_ratio = if suite.total_rt_imports > 0 {
        (suite.total_rt_imports_copied as f64) / (suite.total_rt_imports as f64)
    } else {
        0.0
    };
    Ok(suite)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_LOG: &str = "\
reims-ctl 0.1.0 started macos-tahoe at 2026-12-05 02:26:58 -0700
2026-12-05T09:26:58.320322Z qemu: -accel whpx: warning: WHPX: Failed to get performance monitoring features, hr=80370300
2026-12-05T09:26:58.323320Z qemu: -accel whpx: warning: WHPX: Hyper-V refuses the TSC deadline timer's register, hr=80370309: the guest is offered no TSC deadline timer
2026-12-05T09:26:58.995730Z qemu: warning: reims-graphics-pci: no pre-fault of the pool: the hypervisor has no WHvAdviseGpaRange
reims-vgpu: rt-diag frames: 152 presented after the first; over-copies a frame mean 3.07 worst 12; over an import mean 2.64 worst 10; bytes mean 471728 worst 23074152; submissions mean 2.36 worst 6; frames of 0, 1-9, 10-99, 100+ over-copies: [38, 103, 11, 0]
reims-vgpu: rt-diag completed handlers on rt's completion thread: 13956 run, p50 0.005 ms, p99 0.025 ms, max 0.214 ms, over 1 ms 0, over 16 ms 0; the longest's releases: none
reims-vgpu: degradation counts: no-copy-buffers 20, pipeline-create-replies 33, pipeline-create-reply-max-ns 4028700, pipeline-create-reply-ns 32265500, pool-take-wait-max-ns 823400, pool-take-wait-ns 2228700, pool-take-waits 6, rt-copied-sync-cpu-ns 678200, rt-imports 18, rt-imports-copied 3, rt-imports-pointer 15, rt-over-copies 14066, rt-over-copies-host-memory 14002, rt-over-copies-pitch 64, rt-over-copy-bytes 313254422623, rt-presents 153, rt-surface-pages-answer-max-ns 943300, rt-surface-pages-answer-ns 3490800, rt-surface-pages-answers 27
";

    #[test]
    fn parses_real_reims_vgpu_log_snippet() {
        let report = parse_reims_log_str("qemu.log", SAMPLE_LOG);
        assert_eq!(report.whpx_warnings.len(), 2);
        assert_eq!(report.no_prefault_warnings.len(), 1);
        let frames = report.frames.expect("frames");
        assert_eq!(frames.presented_after_first, 152);
        assert!((frames.over_copies_mean - 3.07).abs() < 1e-6);
        assert_eq!(frames.over_copies_worst, 12);
        assert_eq!(frames.bytes_worst, 23_074_152);
        assert_eq!(frames.over_copy_buckets, [38, 103, 11, 0]);

        let handlers = report.completed_handlers.expect("handlers");
        assert_eq!(handlers.run, 13_956);
        assert!((handlers.p99_ms - 0.025).abs() < 1e-6);
        assert_eq!(handlers.over_16ms, 0);

        let deg = &report.degradation;
        assert_eq!(deg.no_copy_buffers, 20);
        assert_eq!(deg.rt_imports, 18);
        assert_eq!(deg.rt_imports_pointer, 15);
        assert_eq!(deg.rt_imports_copied, 3);
        assert!((deg.rt_imports_copied_ratio - (3.0 / 18.0)).abs() < 1e-9);
        assert_eq!(deg.rt_over_copies, 14_066);
        assert_eq!(deg.rt_over_copy_bytes, 313_254_422_623);
        assert_eq!(deg.rt_presents, 153);
        assert_eq!(deg.pool_take_waits, 6);
        assert_eq!(deg.pipeline_create_replies, 33);
        assert_eq!(deg.rt_surface_pages_answers, 27);
        assert_eq!(deg.rt_copied_sync_cpu_ns, 678_200);
    }
}
