//! Live I/O benchmark report v1. Reduce raw, ordered AB/BA/AB observations before computing any ratios.

use super::{IoWorkloadMetric, Q35_BLOCK_SIZE};
use crate::quiet_window::{MAX_SPREAD_PCT, QuietWindowSample, hot_spread_pct};
use crate::{SampleSummary, process::ProcessCpuSample};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf, time::Duration};
use vmm_contracts::VmmError;

pub const READS: usize = 1024;
pub const PORT_READS: u64 = 100_000;
pub const IDLE_MS: u64 = 30_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Engine {
    FyRun,
    QemuWhpx,
}

use Engine::{FyRun, QemuWhpx};
pub const ORDER: [Engine; 6] = [FyRun, QemuWhpx, QemuWhpx, FyRun, FyRun, QemuWhpx];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Verdict {
    Clean,
    Contaminated,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Window {
    pub host: Identity,
    pub before: Probe,
    pub after: Probe,
    pub samples: usize,
    pub contaminated_samples: usize,
    pub peak_net_background_cpu_pct: f64,
    pub contaminated: bool,
    pub exclusive: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub cpu: String,
    pub windows: u32,
    pub power_plan: String,
    /// Kernel, assembled initramfs, FyRun and QEMU, in that order.
    pub sha256: [String; 4],
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LiveIoConfig {
    pub kernel: PathBuf,
    pub initrd: PathBuf,
    pub reims: PathBuf,
    pub qemu: PathBuf,
    pub memory_mib: usize,
    pub vcpus: u8,
    pub output: PathBuf,
}

impl LiveIoConfig {
    pub(super) fn check_parity(&self) -> Result<(), VmmError> {
        if self.vcpus != 2 || self.memory_mib != 512 || self.reims == self.qemu {
            return Err(invalid("require distinct engines, 2 CPUs and 512 MiB"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Probe {
    pub host_cpu_pct: f64,
    pub free_ram_gib: f64,
    pub contaminated: bool,
}

impl Window {
    pub fn clean(&self) -> bool {
        self.exclusive
            && self.samples > 0
            && self.contaminated_samples == 0
            && !self.contaminated
            && [&self.before, &self.after].iter().all(|p| {
                !p.contaminated
                    && QuietWindowSample::single_core(
                        p.host_cpu_pct,
                        self.peak_net_background_cpu_pct,
                        p.free_ram_gib,
                    )
                    .clean()
            })
    }
}

fn invalid(message: &str) -> VmmError {
    VmmError::InvalidConfig(format!("live_io: {message}"))
}

fn positive(v: f64) -> Result<f64, VmmError> {
    if !v.is_finite() || v <= 0. {
        return Err(invalid("non-finite or non-positive measurement"));
    }
    Ok(v)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BlockReads {
    pub wall_ns: u64,
    pub latency_ns: Vec<u64>,
}

impl BlockReads {
    pub fn metric(&self, name: &str) -> Result<IoWorkloadMetric, VmmError> {
        let sum: u128 = self.latency_ns.iter().map(|&n| u128::from(n)).sum();
        if self.latency_ns.len() != READS
            || self.latency_ns.contains(&0)
            || sum > u128::from(self.wall_ns)
        {
            return Err(invalid(
                "incorrect 4K operation count, latency or elapsed time",
            ));
        }
        let us: Vec<_> = self.latency_ns.iter().map(|&n| n as f64 / 1000.).collect();
        let iops = READS as f64 * 1e9 / self.wall_ns as f64;
        Ok(IoWorkloadMetric {
            name: name.into(),
            ops: READS,
            total_wall_ms: self.wall_ns as f64 / 1e6,
            iops,
            throughput_mib_s: iops * Q35_BLOCK_SIZE as f64 / 1048576.,
            latency_us: SampleSummary::from_samples(&us).ok_or_else(|| invalid("empty I/O"))?,
        })
    }
}

/// Only a complete, ordered guest transcript is evidence. Ignore unrelated kernel lines.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Guest {
    pub nvme: BlockReads,
    pub virtio_blk: BlockReads,
    pub port_reads: u64,
    pub port_wall_ns: u64,
}

impl Guest {
    /// Only LF or CRLF completes a marker, regardless of later serial fragments.
    pub fn has_marker(log: &str, marker: &str) -> bool {
        log.split_inclusive('\n')
            .any(|line| matches!(line.strip_prefix(marker), Some("\n" | "\r\n")))
    }

    pub fn parse(serial: &str) -> Result<Self, VmmError> {
        let mut lines = serial.lines().filter_map(|s| s.strip_prefix("E006 "));
        let err = || invalid("missing, duplicated or malformed guest markers");
        let numbers = |line: Option<&str>, prefix: &str| {
            line.and_then(|l| l.strip_prefix(prefix))
                .ok_or_else(err)?
                .split_ascii_whitespace()
                .map(|s| s.parse::<u64>().map_err(|_| err()))
                .collect::<Result<Vec<_>, _>>()
        };
        let block = |line, prefix| {
            let values = numbers(line, prefix)?;
            let (&wall_ns, rest) = values.split_first().ok_or_else(err)?;
            Ok::<_, VmmError>(BlockReads {
                wall_ns,
                latency_ns: rest.to_vec(),
            })
        };
        if lines.next() != Some("READY") || lines.next() != Some("BUSY") {
            return Err(err());
        }
        let nvme = block(lines.next(), "NVME ")?;
        let virtio_blk = block(lines.next(), "BLK ")?;
        let batch = numbers(lines.next(), "INB ")?;
        let &[port_reads, port_wall_ns] = batch.as_slice() else {
            return Err(err());
        };
        if lines.next() != Some("DONE") || lines.next().is_some() {
            return Err(err());
        }
        let guest = Self {
            nvme,
            virtio_blk,
            port_reads,
            port_wall_ns,
        };
        guest.metrics()?;
        Ok(guest)
    }

    fn metrics(&self) -> Result<[f64; 10], VmmError> {
        if self.port_reads != PORT_READS || self.port_wall_ns == 0 {
            return Err(invalid("incomplete IoPortAccess batch"));
        }
        let n = self.nvme.metric("NVMe")?;
        let b = self.virtio_blk.metric("VirtIO-Blk")?;
        let ns = self.port_wall_ns as f64 / self.port_reads as f64;
        Ok([
            n.latency_us.p50,
            n.latency_us.p95,
            n.latency_us.p99,
            n.iops,
            b.latency_us.p50,
            b.latency_us.p95,
            b.latency_us.p99,
            b.iops,
            1e9 / ns,
            ns / 1000.,
        ])
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Trial {
    pub engine: Engine,
    pub pid: u32,
    pub confirmed_dead_after_drop: bool,
    pub boot_ms: f64,
    pub idle_cpu_ms: f64,
    pub idle_wall_ms: f64,
    pub guest: Guest,
    pub window: Window,
    pub whpx_warnings: Vec<String>,
}

impl Trial {
    /// Sleep may return before the sample clock reaches the target. Keep both counters paired.
    pub fn idle_end(
        start_ms: f64,
        target_ms: u64,
        mut sample_after: impl FnMut(Duration) -> Result<ProcessCpuSample, VmmError>,
    ) -> Result<ProcessCpuSample, VmmError> {
        for attempt in 0..=16 {
            let delay = if attempt == 0 { target_ms } else { 1 };
            let end = sample_after(Duration::from_millis(delay))?;
            if end.wall_ms - start_ms >= target_ms as f64 {
                return Ok(end);
            }
        }
        Err(invalid("idle sample still short after bounded tail wait"))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Metric {
    BootMs,
    IdleCpuMsPerSec,
    IdleCorePct,
    NvmeP50Us,
    NvmeP95Us,
    NvmeP99Us,
    NvmeIops,
    BlkP50Us,
    BlkP95Us,
    BlkP99Us,
    BlkIops,
    PortExitsPerSec,
    PortMeanUs,
}

use Metric::*;

const METRICS: [(Metric, &str); 13] = [
    (BootMs, "Cold boot (ms)"),
    (IdleCpuMsPerSec, "Idle CPU (ms/s)"),
    (IdleCorePct, "Idle CPU (% of one core)"),
    (NvmeP50Us, "NVMe P50 (µs)"),
    (NvmeP95Us, "NVMe P95 (µs)"),
    (NvmeP99Us, "NVMe P99 (µs)"),
    (NvmeIops, "NVMe IOPS"),
    (BlkP50Us, "VirtIO-Blk P50 (µs)"),
    (BlkP95Us, "VirtIO-Blk P95 (µs)"),
    (BlkP99Us, "VirtIO-Blk P99 (µs)"),
    (BlkIops, "VirtIO-Blk IOPS"),
    (PortExitsPerSec, "IoPortAccess (exits/s)"),
    (PortMeanUs, "IoPortAccess (µs/exit)"),
];

impl Metric {
    fn higher_is_better(self) -> bool {
        matches!(self, NvmeIops | BlkIops | PortExitsPerSec)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Statistic {
    pub median: f64,
    pub spread_pct: f64,
    pub cv_pct: f64,
}

impl Statistic {
    pub fn measure(samples: [f64; 3]) -> Result<Self, VmmError> {
        let spread_pct =
            hot_spread_pct(&samples).ok_or_else(|| invalid("invalid timing series"))?;
        let summary =
            SampleSummary::from_samples(&samples).ok_or_else(|| invalid("empty series"))?;
        let mean = positive(summary.mean)?;
        let variance = samples.iter().map(|x| (x / mean - 1.).powi(2)).sum::<f64>() / 3.;
        Ok(Self {
            median: summary.p50,
            spread_pct,
            cv_pct: variance.sqrt() * 100.,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LiveIoRow {
    pub engine: Engine,
    pub sample_count: usize,
    pub metrics: BTreeMap<Metric, Statistic>,
    pub verdict: Verdict,
}

impl LiveIoRow {
    fn reduce(engine: Engine, trials: &[Trial]) -> Result<Self, VmmError> {
        let mut clean = true;
        let mut series = Vec::new();
        for t in trials.iter().filter(|t| t.engine == engine) {
            if t.pid == 0
                || !t.confirmed_dead_after_drop
                || positive(t.idle_wall_ms)? < IDLE_MS as f64
            {
                return Err(invalid("unverified teardown or truncated idle window"));
            }
            clean &= t.window.clean();
            let idle = positive(t.idle_cpu_ms)? * 1000. / t.idle_wall_ms;
            let mut values = [0.; METRICS.len()];
            values[..3].copy_from_slice(&[t.boot_ms, idle, idle / 10.]);
            values[3..].copy_from_slice(&t.guest.metrics()?);
            series.push(values);
        }
        let [a, b, c] = series.as_slice() else {
            return Err(invalid("need three runs per engine"));
        };
        let mut metrics = BTreeMap::new();
        for (i, (key, _)) in METRICS.iter().enumerate() {
            let stat = Statistic::measure([a[i], b[i], c[i]])?;
            if matches!(key, BootMs | NvmeIops | BlkIops | PortExitsPerSec) {
                clean &= stat.spread_pct <= MAX_SPREAD_PCT;
            }
            metrics.insert(*key, stat);
        }
        let verdict = if clean {
            Verdict::Clean
        } else {
            Verdict::Contaminated
        };
        Ok(Self {
            engine,
            sample_count: series.len(),
            metrics,
            verdict,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LiveIoComparison {
    /// Reims/QEMU for fixed-work rates. QEMU/Reims for durations and CPU costs.
    pub reims_speedup: BTreeMap<Metric, f64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(try_from = "Evidence")]
pub struct LiveIoReport {
    pub schema_version: u32,
    pub config: LiveIoConfig,
    pub trials: Vec<Trial>,
    pub reims: LiveIoRow,
    pub qemu: LiveIoRow,
    pub verdict: Verdict,
    pub comparison: Option<LiveIoComparison>,
}

// Treat all persisted summary fields as display data. Recompute even the verdict on import.
#[derive(Deserialize)]
struct Evidence {
    schema_version: u32,
    config: LiveIoConfig,
    trials: Vec<Trial>,
}

impl TryFrom<Evidence> for LiveIoReport {
    type Error = VmmError;

    fn try_from(raw: Evidence) -> Result<Self, Self::Error> {
        if raw.schema_version != 1 {
            return Err(invalid("unsupported report version"));
        }
        Self::build(raw.config, raw.trials)
    }
}

impl LiveIoReport {
    pub fn build(config: LiveIoConfig, trials: Vec<Trial>) -> Result<Self, VmmError> {
        config.check_parity()?;
        if !trials.iter().map(|t| t.engine).eq(ORDER) {
            return Err(invalid("require the entire AB/BA/AB matrix"));
        }
        let host = &trials[0].window.host;
        if host.cpu.is_empty()
            || host.power_plan.is_empty()
            || host.windows == 0
            || host.sha256[2] == host.sha256[3]
            || host
                .sha256
                .iter()
                .any(|s| s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()))
            || trials.iter().any(|t| t.window.host != *host)
        {
            return Err(invalid(
                "missing or changed host, power plan or input identity",
            ));
        }
        let reims = LiveIoRow::reduce(FyRun, &trials)?;
        let qemu = LiveIoRow::reduce(QemuWhpx, &trials)?;
        let verdict = if reims.verdict == Verdict::Clean && qemu.verdict == Verdict::Clean {
            Verdict::Clean
        } else {
            Verdict::Contaminated
        };
        let mut comparison = None;
        if verdict == Verdict::Clean {
            let mut reims_speedup = BTreeMap::new();
            for (key, _) in METRICS {
                let (r, q) = (reims.metrics[&key].median, qemu.metrics[&key].median);
                reims_speedup.insert(
                    key,
                    positive(if key.higher_is_better() { r / q } else { q / r })?,
                );
            }
            comparison = Some(LiveIoComparison { reims_speedup });
        }
        Ok(Self {
            schema_version: 1,
            config,
            trials,
            reims,
            qemu,
            verdict,
            comparison,
        })
    }

    pub fn markdown(&self) -> String {
        let mut md = format!(
            "# Live I/O Bench · {}\n\n{} vCPUs · {} MiB · 3 cold boots per engine · 4 KiB direct reads\n\n\
             Median [spread %, CV %]. Speedup > 1 favors FyRun. Rates use R/Q, costs use Q/R.\n\n\
             | Metric | FyRun | QEMU WHPX | Speedup |\n|---|---:|---:|---:|\n",
            if self.verdict == Verdict::Clean {
                "CLEAN"
            } else {
                "CONTAMINATED"
            },
            self.config.vcpus,
            self.config.memory_mib
        );
        for (key, label) in METRICS {
            let cell = |row: &LiveIoRow| {
                row.metrics.get(&key).map_or_else(
                    || "—".into(),
                    |s| format!("{:.4} [{:.2}, {:.2}]", s.median, s.spread_pct, s.cv_pct),
                )
            };
            let ratio = self
                .comparison
                .as_ref()
                .and_then(|c| c.reims_speedup.get(&key))
                .map_or_else(|| "—".into(), |x| format!("{x:.5}×"));
            md.push_str(&format!(
                "| {label} | {} | {} | {ratio} |\n",
                cell(&self.reims),
                cell(&self.qemu)
            ));
        }
        md.push_str("\nIoPortAccess counts timed COM1 status reads only. Idle uses host wall seconds.\n\n\
                     | Engine | PID | Pre / peak / post CPU % | Pre / post GiB | Window |\n|---|---:|---:|---:|---|\n");
        for t in &self.trials {
            let w = &t.window;
            md.push_str(&format!(
                "| {:?} | {} | {:.2} / {:.2} / {:.2} | {:.2} / {:.2} | {} |\n",
                t.engine,
                t.pid,
                w.before.host_cpu_pct,
                w.peak_net_background_cpu_pct,
                w.after.host_cpu_pct,
                w.before.free_ram_gib,
                w.after.free_ram_gib,
                if w.clean() { "CLEAN" } else { "CONTAMINATED" }
            ));
        }
        md
    }
}
