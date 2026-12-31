//! Pure exit-profile data types shared across JIT and interpreter-only targets.
use std::cmp::Reverse;

#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
pub enum ExitReasonBucket {
    UnsupportedIntExt,
    UnsupportedMemExt,
    UnsupportedCrypto,
    UnsupportedOtherOpcode,
    MemFastMissScalar,
    MemFastMissVector,
    FpFpenOrFpcrBail,
    SysregOrBarrier,
    AtomicOrExclusiveFallback,
    DispatchNoWordOrFault,
}

impl ExitReasonBucket {
    pub const ALL: [Self; 10] = [
        Self::UnsupportedIntExt,
        Self::UnsupportedMemExt,
        Self::UnsupportedCrypto,
        Self::UnsupportedOtherOpcode,
        Self::MemFastMissScalar,
        Self::MemFastMissVector,
        Self::FpFpenOrFpcrBail,
        Self::SysregOrBarrier,
        Self::AtomicOrExclusiveFallback,
        Self::DispatchNoWordOrFault,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::UnsupportedIntExt => "unsupported_int_ext",
            Self::UnsupportedMemExt => "unsupported_mem_ext",
            Self::UnsupportedCrypto => "unsupported_crypto",
            Self::UnsupportedOtherOpcode => "unsupported_other_opcode",
            Self::MemFastMissScalar => "mem_fast_miss_scalar",
            Self::MemFastMissVector => "mem_fast_miss_vector",
            Self::FpFpenOrFpcrBail => "fp_fpen_or_fpcr_bail",
            Self::SysregOrBarrier => "sysreg_or_barrier",
            Self::AtomicOrExclusiveFallback => "atomic_or_exclusive_fallback",
            Self::DispatchNoWordOrFault => "dispatch_no_word_or_fault",
        }
    }
}

const TOP_N: usize = 16;
pub(crate) const TOP_SLOW: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Candidate {
    key: (ExitReasonBucket, u32),
    estimate: u64,
    error: u64,
}

impl Candidate {
    const EMPTY: Self = Self {
        key: (ExitReasonBucket::DispatchNoWordOrFault, 0),
        estimate: 0,
        error: 0,
    };

    fn hits(self) -> u64 {
        self.estimate - self.error
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HeavyHitters<const N: usize> {
    entries: [Candidate; N],
    truncated: bool,
}

impl<const N: usize> Default for HeavyHitters<N> {
    fn default() -> Self {
        Self {
            entries: [Candidate::EMPTY; N],
            truncated: false,
        }
    }
}

impl<const N: usize> HeavyHitters<N> {
    #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
    fn track(&mut self, key: (ExitReasonBucket, u32)) {
        let mut least = 0;
        for (i, candidate) in self.entries.iter().enumerate() {
            if candidate.estimate == 0 {
                least = i;
                break;
            }
            if candidate.key == key {
                self.entries[i].estimate += 1;
                return;
            }
            if candidate.estimate < self.entries[least].estimate {
                least = i;
            }
        }
        let error = self.entries[least].estimate;
        self.truncated |= error != 0;
        self.entries[least] = Candidate {
            key,
            estimate: error + 1,
            error,
        };
    }

    fn active(&self) -> impl Iterator<Item = Candidate> + '_ {
        self.entries.iter().copied().take_while(|c| c.estimate != 0)
    }

    fn ranked(&self) -> Vec<Candidate> {
        let mut entries: Vec<_> = self.active().collect();
        entries.sort_unstable_by_key(|c| (Reverse(c.hits()), c.key));
        entries
    }

    fn missing_bound(&self) -> u64 {
        if self.truncated {
            self.entries
                .iter()
                .map(|c| c.estimate)
                .min()
                .unwrap_or_default()
        } else {
            0
        }
    }

    fn merge(&mut self, other: &Self) {
        // Preserve the original admission order for a single active worker.
        if other.entries[0].estimate == 0 {
            return;
        }
        if self.entries[0].estimate == 0 {
            *self = *other;
            return;
        }
        // A missing key has [0, min estimate] hits after eviction. Add that
        // uncertainty to BOTH fields so it never increases reported hits.
        let (left, right) = (self.missing_bound(), other.missing_bound());
        let mut union = Vec::with_capacity(2 * N);
        for mut c in self.active() {
            if let Some(d) = other.active().find(|d| d.key == c.key) {
                c.estimate += d.estimate;
                c.error += d.error;
            } else {
                c.estimate += right;
                c.error += right;
            }
            union.push(c);
        }
        for mut d in other.active() {
            if !self.active().any(|c| c.key == d.key) {
                d.estimate += left;
                d.error += left;
                union.push(d);
            }
        }
        // Retain the largest upper bounds so the new minimum still bounds
        // every discarded key. Even two exact inputs may lose entries here.
        union.sort_unstable_by_key(|c| (Reverse(c.estimate), Reverse(c.hits()), c.key));
        self.truncated |= other.truncated || union.len() > N;
        for (slot, c) in self.entries.iter_mut().zip(union) {
            *slot = c;
        }
    }
}

/// Snapshot covering only enabled intervals since the last reset.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ExitProfile {
    counts: [u64; ExitReasonBucket::ALL.len()],
    other: HeavyHitters<TOP_N>,
    slow: HeavyHitters<TOP_SLOW>,
}

impl ExitProfile {
    #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
    pub(crate) fn record(&mut self, bucket: ExitReasonBucket, word: Option<u32>) {
        self.counts[bucket as usize] += 1;
        if let Some(word) = word {
            self.slow.track((bucket, word));
            if bucket == ExitReasonBucket::UnsupportedOtherOpcode {
                self.other.track((bucket, word));
            }
        }
    }

    pub fn count(&self, bucket: ExitReasonBucket) -> u64 {
        self.counts[bucket as usize]
    }

    pub fn total(&self) -> u64 {
        self.counts.iter().sum()
    }

    /// Use the retired delta from the same sampling interval, including native work.
    pub fn per_million(&self, bucket: ExitReasonBucket, retired: u64) -> Option<f64> {
        (retired != 0).then(|| self.count(bucket) as f64 * 1e6 / retired as f64)
    }

    /// Up to 16 heavy hitters, in descending order of observed hits since admission.
    /// Counts are exact until eviction. Never transfer an evicted word's hits to its successor.
    pub fn top_other_opcodes(&self) -> Vec<(u32, u64)> {
        self.other
            .ranked()
            .into_iter()
            .map(|c| (c.key.1, c.hits()))
            .collect()
    }

    pub fn other_opcodes_truncated(&self) -> bool {
        self.other.truncated
    }

    /// Lower-bound hits across all buckets with an available instruction word.
    pub fn top_slow_opcodes(&self) -> Vec<(ExitReasonBucket, u32, u64)> {
        self.slow
            .ranked()
            .into_iter()
            .map(|c| (c.key.0, c.key.1, c.hits()))
            .collect()
    }

    pub fn slow_opcodes_truncated(&self) -> bool {
        self.slow.truncated
    }

    /// Add a disjoint sampling interval. Bucket totals are always exact.
    pub fn merge(&mut self, other: &Self) {
        for (count, delta) in self.counts.iter_mut().zip(other.counts) {
            *count += delta;
        }
        self.other.merge(&other.other);
        self.slow.merge(&other.slow);
    }
}
