//! Shared quiet-window host-load and timing-spread validator.

use serde::{Deserialize, Serialize};

pub const DEFAULT_MAX_BG_CPU_PCT: f64 = 15.0;
pub const SINGLE_CORE_MAX_BG_CPU_PCT: f64 = 35.0;
pub const MIN_FREE_RAM_GIB: f64 = 8.0;
pub const MAX_SPREAD_PCT: f64 = 10.0;

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct QuietWindowSample {
    pub pre_cpu_pct: f64,
    pub post_cpu_pct: f64,
    pub max_bg_cpu_pct: f64,
    pub free_ram_gib: f64,
    pub contaminated: bool,
}

impl QuietWindowSample {
    pub fn new(pre_cpu_pct: f64, post_cpu_pct: f64, free_ram_gib: f64) -> Self {
        Self::with_limit(
            pre_cpu_pct,
            post_cpu_pct,
            DEFAULT_MAX_BG_CPU_PCT,
            free_ram_gib,
        )
    }

    pub fn single_core(pre_cpu_pct: f64, post_cpu_pct: f64, free_ram_gib: f64) -> Self {
        Self::with_limit(
            pre_cpu_pct,
            post_cpu_pct,
            SINGLE_CORE_MAX_BG_CPU_PCT,
            free_ram_gib,
        )
    }

    pub fn with_limit(
        pre_cpu_pct: f64,
        post_cpu_pct: f64,
        max_bg_cpu_pct: f64,
        free_ram_gib: f64,
    ) -> Self {
        let mut sample = Self {
            pre_cpu_pct,
            post_cpu_pct,
            max_bg_cpu_pct,
            free_ram_gib,
            contaminated: false,
        };
        sample.contaminated = !sample.clean();
        sample
    }

    /// Rechecks raw fields as well as the external flag when importing measurements.
    pub fn clean(&self) -> bool {
        self.max_bg_cpu_pct.is_finite()
            && self.max_bg_cpu_pct > 0.0
            && self.max_bg_cpu_pct <= SINGLE_CORE_MAX_BG_CPU_PCT
            && !self.contaminated
            && self.pre_cpu_pct.is_finite()
            && self.pre_cpu_pct >= 0.0
            && self.pre_cpu_pct <= self.max_bg_cpu_pct
            && self.post_cpu_pct.is_finite()
            && self.post_cpu_pct >= 0.0
            && self.post_cpu_pct <= self.max_bg_cpu_pct
            && self.free_ram_gib.is_finite()
            && self.free_ram_gib >= MIN_FREE_RAM_GIB
    }
}

fn valid_timings(samples: &[f64; 3]) -> bool {
    samples.iter().all(|v| v.is_finite() && *v > 0.0)
}

/// Returns the median of three timing samples.
pub fn median(samples: &[f64; 3]) -> f64 {
    let mut sorted = *samples;
    sorted.sort_by(f64::total_cmp);
    sorted[1]
}

/// Spread of three hot wall samples as a percentage of their median.
pub fn hot_spread_pct(hot_wall_ms: &[f64; 3]) -> Option<f64> {
    if !valid_timings(hot_wall_ms) {
        return None;
    }
    let mut sorted = *hot_wall_ms;
    sorted.sort_by(f64::total_cmp);
    let spread = (sorted[2] - sorted[0]) / sorted[1] * 100.0;
    spread.is_finite().then_some(spread)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_and_single_core_window_limits_fail_closed() {
        assert_eq!(
            QuietWindowSample::single_core(1.0, 1.0, 12.0).max_bg_cpu_pct,
            SINGLE_CORE_MAX_BG_CPU_PCT
        );
        assert_eq!(
            QuietWindowSample::new(1.0, 1.0, 12.0).max_bg_cpu_pct,
            DEFAULT_MAX_BG_CPU_PCT
        );
        assert!(QuietWindowSample::new(15.0, 15.0, 12.0).clean());
        assert!(QuietWindowSample::single_core(25.0, 25.0, 12.0).clean());
        assert!(QuietWindowSample::single_core(25.0, 25.0, MIN_FREE_RAM_GIB).clean());

        for (pre, post) in [(15.1, 0.0), (8.0, 15.1), (f64::NAN, 1.0), (-0.1, 1.0)] {
            let mut window = QuietWindowSample::new(pre, post, 12.0);
            assert!(window.contaminated && !window.clean());
            window.contaminated = false;
            assert!(!window.clean());
        }

        for (pre, post) in [(35.1, 1.0), (1.0, 35.1)] {
            let window = QuietWindowSample::single_core(pre, post, 12.0);
            assert!(window.contaminated && !window.clean());
        }

        let low_ram = QuietWindowSample::single_core(25.0, 25.0, MIN_FREE_RAM_GIB - 0.1);
        assert!(low_ram.contaminated && !low_ram.clean());

        let mut forced_dirty = QuietWindowSample::new(5.0, 5.0, 12.0);
        assert!(forced_dirty.clean());
        forced_dirty.contaminated = true;
        assert!(!forced_dirty.clean());

        for limit in [0.0, -1.0, 35.1, f64::NAN, f64::INFINITY] {
            assert!(!QuietWindowSample::with_limit(1.0, 1.0, limit, 12.0).clean());
        }
    }

    #[test]
    fn median_and_hot_spread_pct_validate_inputs() {
        assert_eq!(median(&[102.0, 100.0, 101.0]), 101.0);
        assert_eq!(median(&[5.0, 5.0, 5.0]), 5.0);

        let exact = hot_spread_pct(&[95.0, 100.0, 105.0]).expect("valid spread");
        assert!((exact - MAX_SPREAD_PCT).abs() < 1e-12);

        let clean = hot_spread_pct(&[97.9, 100.0, 102.1]).expect("valid spread");
        assert!((clean - 4.2).abs() < 1e-9);

        let noisy = hot_spread_pct(&[95.0, 100.0, 105.1]).expect("valid spread");
        assert!(noisy > MAX_SPREAD_PCT);

        for invalid in [
            [0.0, 100.0, 101.0],
            [-1.0, 100.0, 101.0],
            [f64::NAN, 100.0, 101.0],
            [f64::INFINITY, 100.0, 101.0],
        ] {
            assert!(hot_spread_pct(&invalid).is_none(), "{invalid:?}");
        }
    }
}
