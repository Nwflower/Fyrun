// SPDX-License-Identifier: GPL-3.0-only
// FyRun Rootstock Monitor host wiring (adapted from local lab commit
// be8b8eec21cbe3b808b4ed57fe3445874d5d7dcc; lab prototype referenced
// qemu-reims-vgpu accel/rootstock commit c1e550be190bddbf69fcaed5217f54ed2223f513,
// original SPDX: GPL-2.0-or-later; no QEMU source copied).

//! Exit counters and lock-free per-64KiB MMIO window timing stats.

use fyrun_machine_arm64::platform::Arm64AddressMap;
use std::sync::atomic::{AtomicU64, Ordering::*};

const MMIO_SLOTS: usize = 64;

pub(crate) struct MmioBuckets {
    keys: [AtomicU64; MMIO_SLOTS],
    counts: [AtomicU64; MMIO_SLOTS],
    ns: [AtomicU64; MMIO_SLOTS],
    overflow: AtomicU64,
}

impl Default for MmioBuckets {
    fn default() -> Self {
        Self {
            keys: std::array::from_fn(|_| AtomicU64::new(0)),
            counts: std::array::from_fn(|_| AtomicU64::new(0)),
            ns: std::array::from_fn(|_| AtomicU64::new(0)),
            overflow: AtomicU64::new(0),
        }
    }
}

impl MmioBuckets {
    pub(crate) fn record(&self, gpa: u64, elapsed_ns: u64) {
        let tag = (gpa & !0xffff) | 1;
        let start = ((gpa >> 16).wrapping_mul(2_654_435_761) as usize) % MMIO_SLOTS;
        for step in 0..MMIO_SLOTS {
            let idx = (start + step) % MMIO_SLOTS;
            let cur = self.keys[idx].load(Relaxed);
            if cur == tag
                || (cur == 0
                    && self.keys[idx]
                        .compare_exchange(0, tag, AcqRel, Relaxed)
                        .is_ok())
            {
                self.counts[idx].fetch_add(1, Relaxed);
                self.ns[idx].fetch_add(elapsed_ns, Relaxed);
                return;
            }
        }
        self.overflow.fetch_add(1, Relaxed);
    }

    pub(crate) fn format_summary(&self, map: &Arm64AddressMap, vmapple: bool) -> Option<String> {
        let mut rows: Vec<(u64, u64, u64)> = (0..MMIO_SLOTS)
            .filter_map(|i| {
                let tag = self.keys[i].load(Relaxed);
                (tag != 0).then(|| {
                    (
                        tag & !1,
                        self.counts[i].load(Relaxed),
                        self.ns[i].load(Relaxed),
                    )
                })
            })
            .collect();
        if rows.is_empty() {
            return None;
        }
        rows.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| b.1.cmp(&a.1)));
        let mut line = String::from("[fyrun] monitor mmio by page:");
        for (base, count, ns) in rows.iter().take(12) {
            let label = device_label(*base, map, vmapple);
            line.push_str(&format!(
                " {label}({base:#x})={}({:.1}ms)",
                count,
                *ns as f64 / 1e6
            ));
        }
        let ov = self.overflow.load(Relaxed);
        if ov > 0 {
            line.push_str(&format!(" overflow={ov}"));
        }
        Some(line)
    }
}

fn device_label(base: u64, map: &Arm64AddressMap, vmapple: bool) -> &'static str {
    let hit = |at: u64, size: u64| size > 0 && base >= (at & !0xffff) && base < at + size;
    if hit(map.pl011, map.pl011_size) {
        "uart"
    } else if hit(map.pl031, map.pl031_size) {
        "pl031"
    } else if map.gicv2m.is_some_and(|at| hit(at, map.gicv2m_size)) {
        "gicv2m"
    } else if hit(map.ecam, map.ecam_size) {
        "ecam"
    } else if vmapple && (0x0040_0000..0x0050_0000).contains(&base) {
        "cfg"
    } else if vmapple && base == 0x2006_0000 {
        "gpio"
    } else if vmapple && base == 0x2007_0000 {
        "pvpanic"
    } else if vmapple && (0x3000_0000..0x3020_0000).contains(&base) {
        "bdif"
    } else if vmapple && (0x3022_0000..0x3024_0000).contains(&base) {
        "aes"
    } else if vmapple && base == 0x3024_0000 {
        "avp-rtc"
    } else if hit(map.pci_mmio, map.pci_mmio_size) {
        "pci"
    } else {
        "other"
    }
}

/// Aggregate exit and device service counters for one monitor run.
#[cfg(all(windows, target_arch = "x86_64"))]
#[derive(Default)]
pub(crate) struct Counts {
    pub(crate) exits: AtomicU64,
    pub(crate) mmio: AtomicU64,
    pub(crate) mmio_ns: AtomicU64,
    pub(crate) retries: AtomicU64,
    pub(crate) calls: AtomicU64,
    pub(crate) lines: AtomicU64,
    pub(crate) unmapped: AtomicU64,
    pub(crate) buckets: MmioBuckets,
}

#[cfg(test)]
mod tests {
    use super::*;
    use fyrun_machine_arm64::platform::Arm64MachineConfig;

    #[test]
    fn buckets_aggregate_sort_and_track_overflow() {
        let map = Arm64MachineConfig::vmapple(16 << 20).address_map();
        let buckets = MmioBuckets::default();
        assert!(buckets.format_summary(&map, true).is_none());
        buckets.record(map.pl011, 2_000_000);
        buckets.record(map.pl011 + 4, 3_000_000);
        buckets.record(0x3001_0408, 10_000_000);
        let summary = buckets.format_summary(&map, true).unwrap();
        let bdif_pos = summary.find("bdif(0x30010000)=1(10.0ms)").unwrap();
        let uart_pos = summary.find("uart(0x20010000)=2(5.0ms)").unwrap();
        assert!(bdif_pos < uart_pos, "{summary}");

        let full = MmioBuckets::default();
        for i in 0..(MMIO_SLOTS as u64 + 3) {
            full.record(0x5000_0000 + (i << 16), 1000);
        }
        let ov_summary = full.format_summary(&map, true).unwrap();
        assert!(ov_summary.contains("overflow=3"), "{ov_summary}");
    }
}
