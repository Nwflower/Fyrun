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

#[derive(Debug, Default, Clone, Copy, Eq, PartialEq)]
#[repr(u8)]
pub enum ExitEdge {
    #[default]
    Unknown = 0,
    SpUnaligned = 1,
    TlbEligibility = 2,
    TlbTagOrAlign = 3,
    TlbSpanEnd = 4,
    ResidentBusy = 5,
    GateOrReserved = 6,
    CasExhausted = 7,
    StoreLineBusy = 8,
    StoreLineReserved = 9,
    UpExclActive = 10,
    DirectSlow = 11,
    DispatchBail = 12,
}

impl ExitEdge {
    pub const ALL: [Self; 13] = [
        Self::Unknown,
        Self::SpUnaligned,
        Self::TlbEligibility,
        Self::TlbTagOrAlign,
        Self::TlbSpanEnd,
        Self::ResidentBusy,
        Self::GateOrReserved,
        Self::CasExhausted,
        Self::StoreLineBusy,
        Self::StoreLineReserved,
        Self::UpExclActive,
        Self::DirectSlow,
        Self::DispatchBail,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::SpUnaligned => "sp_unaligned",
            Self::TlbEligibility => "tlb_eligibility",
            Self::TlbTagOrAlign => "tlb_tag_or_align",
            Self::TlbSpanEnd => "tlb_span_end",
            Self::ResidentBusy => "resident_busy",
            Self::GateOrReserved => "gate_or_reserved",
            Self::CasExhausted => "cas_exhausted",
            Self::StoreLineBusy => "store_line_busy",
            Self::StoreLineReserved => "store_line_reserved",
            Self::UpExclActive => "up_excl_active",
            Self::DirectSlow => "direct_slow",
            Self::DispatchBail => "dispatch_bail",
        }
    }
}

#[derive(Debug, Default, Clone, Copy, Eq, PartialEq)]
#[repr(u8)]
pub enum DispatchBailReason {
    #[default]
    None = 0,
    FetchOrWindow = 1,
    PublishOrLookupMiss = 2,
    FastNativeLost = 3,
    TlbiEpochChanged = 4,
    RemoteEventsReplayed = 5,
    PureWakeup = 6,
    IrqPending = 7,
    ZeroStepOther = 8,
}

impl DispatchBailReason {
    pub const ALL: [Self; 9] = [
        Self::None,
        Self::FetchOrWindow,
        Self::PublishOrLookupMiss,
        Self::FastNativeLost,
        Self::TlbiEpochChanged,
        Self::RemoteEventsReplayed,
        Self::PureWakeup,
        Self::IrqPending,
        Self::ZeroStepOther,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::FetchOrWindow => "fetch_or_window",
            Self::PublishOrLookupMiss => "publish_or_lookup_miss",
            Self::FastNativeLost => "fast_native_lost",
            Self::TlbiEpochChanged => "tlbi_epoch_changed",
            Self::RemoteEventsReplayed => "remote_events_replayed",
            Self::PureWakeup => "pure_wakeup",
            Self::IrqPending => "irq_pending",
            Self::ZeroStepOther => "zero_step_other",
        }
    }
}

const TOP_N: usize = 16;
pub const TOP_SLOW: usize = 32;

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
    pub edge_counts: [u64; ExitEdge::ALL.len()],
    pub atomic_edge_counts: [u64; ExitEdge::ALL.len()],
    /// Lock-free SMP store mode, then all other modes.
    pub atomic_mode_counts: [u64; 2],
    pub dispatch_bail_counts: [u64; DispatchBailReason::ALL.len()],
    /// Fast entry denied, exclusive head re-keyed, and cache hits within the latter.
    pub guarded_source_counts: [u64; 3],
    other: HeavyHitters<TOP_N>,
    slow: HeavyHitters<TOP_SLOW>,
}

impl ExitProfile {
    #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
    pub fn record(&mut self, bucket: ExitReasonBucket, word: Option<u32>) {
        self.record_attributed(
            bucket,
            word,
            ExitEdge::Unknown,
            DispatchBailReason::None,
            false,
        );
    }

    #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
    pub fn record_attributed(
        &mut self,
        bucket: ExitReasonBucket,
        word: Option<u32>,
        edge: ExitEdge,
        bail: DispatchBailReason,
        lockfree: bool,
    ) {
        self.counts[bucket as usize] += 1;
        self.edge_counts[edge as usize] += 1;
        if bucket == ExitReasonBucket::AtomicOrExclusiveFallback {
            self.atomic_edge_counts[edge as usize] += 1;
            self.atomic_mode_counts[usize::from(!lockfree)] += 1;
        }
        if bucket == ExitReasonBucket::DispatchNoWordOrFault {
            self.dispatch_bail_counts[bail as usize] += 1;
        }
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
        fn add<const N: usize>(counts: &mut [u64; N], other: &[u64; N]) {
            for (count, delta) in counts.iter_mut().zip(other) {
                *count += delta;
            }
        }
        add(&mut self.counts, &other.counts);
        add(&mut self.edge_counts, &other.edge_counts);
        add(&mut self.atomic_edge_counts, &other.atomic_edge_counts);
        add(&mut self.atomic_mode_counts, &other.atomic_mode_counts);
        add(&mut self.dispatch_bail_counts, &other.dispatch_bail_counts);
        add(
            &mut self.guarded_source_counts,
            &other.guarded_source_counts,
        );
        self.other.merge(&other.other);
        self.slow.merge(&other.slow);
    }
}
