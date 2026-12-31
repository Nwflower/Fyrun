//! Field-level VMState snapshot differential and transactional save/restore oracle.

use std::io::Cursor;
use std::time::Instant;

use fyrun_machine_x86::Machine;
use fyrun_types::VmmError;

use super::q35_diff::Q35SnapshotBench;
use super::q35_vmstate_parse::parse_snapshot_spans;
use crate::SampleSummary;

fn err(msg: impl Into<String>) -> VmmError {
    VmmError::VmState(msg.into())
}

/// One parsed byte range inside a serialized VMState stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Q35SnapshotSpan {
    pub label: String,
    pub start: usize,
    pub end: usize,
    /// Bitmask of byte bits permitted to drift when live timer drift is enabled.
    pub allowed_diff_mask: u8,
}

/// Field-level comparison result for two VMState snapshots.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Q35SnapshotComparison {
    pub exact: bool,
    pub mismatched_bytes: usize,
    pub allowed_timer_bytes: usize,
    pub unexpected_bytes: usize,
    pub fields: Vec<String>,
    pub first_mismatch_offset: Option<usize>,
    pub last_mismatch_offset: Option<usize>,
}

/// Parses a VMState stream into exact byte spans for every device section and Q35 field.
pub fn q35_snapshot_spans(
    bytes: &[u8],
    range_count: usize,
) -> Result<Vec<Q35SnapshotSpan>, VmmError> {
    parse_snapshot_spans(bytes, range_count)
}

/// Compares two snapshots field-by-field; only whitelisted live-WHP timer fields may differ.
pub fn compare_q35_snapshots(
    a: &[u8],
    b: &[u8],
    range_count: usize,
    allow_live_timer_drift: bool,
) -> Result<Q35SnapshotComparison, VmmError> {
    if a.len() != b.len() {
        return Err(err(format!(
            "snapshot length mismatch {} vs {}",
            a.len(),
            b.len()
        )));
    }
    let spans_a = q35_snapshot_spans(a, range_count)?;
    let spans_b = q35_snapshot_spans(b, range_count)?;
    if spans_a.len() != spans_b.len() {
        return Err(err("snapshot field count mismatch"));
    }
    for (x, y) in spans_a.iter().zip(&spans_b) {
        if x.label != y.label || x.start != y.start || x.end != y.end {
            return Err(err("snapshot field layout mismatch"));
        }
        if x.allowed_diff_mask != y.allowed_diff_mask {
            return Err(err(format!(
                "snapshot timer policy mismatch on {} (LVT timer vector must match)",
                x.label
            )));
        }
    }
    if a == b {
        return Ok(Q35SnapshotComparison {
            exact: true,
            mismatched_bytes: 0,
            allowed_timer_bytes: 0,
            unexpected_bytes: 0,
            fields: Vec::new(),
            first_mismatch_offset: None,
            last_mismatch_offset: None,
        });
    }
    let mut allowed = 0usize;
    let mut unexpected = 0usize;
    let mut fields: Vec<String> = Vec::new();
    let mut first = None;
    let mut last = None;
    let mut span_idx = 0usize;
    for i in 0..a.len() {
        if a[i] == b[i] {
            continue;
        }
        while span_idx < spans_a.len() && i >= spans_a[span_idx].end {
            span_idx += 1;
        }
        let span = spans_a.get(span_idx).filter(|s| i >= s.start && i < s.end);
        let allowed_mask = if allow_live_timer_drift {
            span.map_or(0, |s| s.allowed_diff_mask)
        } else {
            0
        };
        if (a[i] ^ b[i]) & !allowed_mask == 0 {
            allowed += 1;
        } else {
            unexpected += 1;
        }
        let label = span.map_or_else(|| "envelope".to_owned(), |s| s.label.clone());
        if !fields.contains(&label) {
            fields.push(label);
        }
        if first.is_none() {
            first = Some(i);
        }
        last = Some(i);
    }
    let comparison = Q35SnapshotComparison {
        exact: false,
        mismatched_bytes: allowed + unexpected,
        allowed_timer_bytes: allowed,
        unexpected_bytes: unexpected,
        fields,
        first_mismatch_offset: first,
        last_mismatch_offset: last,
    };
    if unexpected > 0 {
        return Err(err(format!(
            "unexpected snapshot drift: {} bytes in fields {:?} (first offset {:?})",
            unexpected, comparison.fields, comparison.first_mismatch_offset
        )));
    }
    Ok(comparison)
}

/// Splits the WHP standard xAPIC page blob into fields with exact allowed diff masks.
///
/// Only the exact 4096-byte xAPIC page layout is whitelisted. IRR1 byte 0 (bit 0,
/// pending LVT timer vector) is permitted to drift only when the LVT Timer register
/// at `0x320` carries the verified vector `0x20`; all other fields are strict.
pub(super) fn lapic_field_spans(blob: &[u8]) -> Vec<(usize, usize, &'static str, u8)> {
    const LAPIC_LEN: usize = 4096;
    const LAPIC_IRR1: usize = 0x210;
    const LAPIC_LVT_TIMER: usize = 0x320;
    const LAPIC_TIMER_COUNT: usize = 0x390;
    const LVT_TIMER_VECTOR: u32 = 0x20;
    if blob.is_empty() {
        return Vec::new();
    }
    if blob.len() != LAPIC_LEN {
        return vec![(0, blob.len(), "lapic", 0)];
    }
    let lvt = u32::from_le_bytes([
        blob[LAPIC_LVT_TIMER],
        blob[LAPIC_LVT_TIMER + 1],
        blob[LAPIC_LVT_TIMER + 2],
        blob[LAPIC_LVT_TIMER + 3],
    ]);
    let irr_mask = if lvt & 0xff == LVT_TIMER_VECTOR {
        0x01
    } else {
        0x00
    };
    vec![
        (0, LAPIC_IRR1, "lapic", 0),
        (
            LAPIC_IRR1,
            LAPIC_IRR1 + 1,
            "lapic.irr1_timer_pending",
            irr_mask,
        ),
        (LAPIC_IRR1 + 1, LAPIC_LVT_TIMER, "lapic", 0),
        (LAPIC_LVT_TIMER, LAPIC_LVT_TIMER + 4, "lapic.lvt_timer", 0),
        (LAPIC_LVT_TIMER + 4, LAPIC_TIMER_COUNT, "lapic", 0),
        (
            LAPIC_TIMER_COUNT,
            LAPIC_TIMER_COUNT + 4,
            "lapic.timer_current_count",
            0xFF,
        ),
        (LAPIC_TIMER_COUNT + 4, LAPIC_LEN, "lapic", 0),
    ]
}

fn merge_option_min(a: Option<usize>, b: Option<usize>) -> Option<usize> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) => Some(x),
        (None, y) => y,
    }
}

fn merge_option_max(a: Option<usize>, b: Option<usize>) -> Option<usize> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.max(y)),
        (Some(x), None) => Some(x),
        (None, y) => y,
    }
}

/// Measures `cycles` save/restore cycles and compares post-restore saves field-by-field.
pub fn run_q35_snapshot_bench(
    machine: &mut Machine,
    cycles: usize,
    hypervisor: &str,
    allow_live_timer_drift: bool,
) -> Result<Q35SnapshotBench, VmmError> {
    if cycles == 0 {
        return Err(VmmError::InvalidConfig(
            "snapshot oracle cycles must be > 0".into(),
        ));
    }
    let mut save_ms = Vec::with_capacity(cycles * 2);
    let mut restore_ms = Vec::with_capacity(cycles);
    let mut snapshot_bytes = 0usize;
    let mut deterministic = true;
    let mut mismatched_bytes = 0usize;
    let mut first_mismatch_offset = None;
    let mut last_mismatch_offset = None;
    let mut drift_fields: Vec<String> = Vec::new();
    let range_count = machine.topology().plan().ranges.len();
    for _ in 0..cycles {
        let mut out = Cursor::new(Vec::new());
        let t0 = Instant::now();
        machine.save(&mut out)?;
        save_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        let saved = out.into_inner();
        snapshot_bytes = saved.len();
        let t0 = Instant::now();
        machine.restore(&mut Cursor::new(saved.as_slice()))?;
        restore_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        let mut again = Cursor::new(Vec::new());
        let t0 = Instant::now();
        machine.save(&mut again)?;
        save_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        let again = again.into_inner();
        if again != saved {
            let cmp = compare_q35_snapshots(&saved, &again, range_count, allow_live_timer_drift)?;
            deterministic = false;
            mismatched_bytes = mismatched_bytes.max(cmp.mismatched_bytes);
            first_mismatch_offset =
                merge_option_min(first_mismatch_offset, cmp.first_mismatch_offset);
            last_mismatch_offset = merge_option_max(last_mismatch_offset, cmp.last_mismatch_offset);
            for field in cmp.fields {
                if !drift_fields.contains(&field) {
                    drift_fields.push(field);
                }
            }
        }
    }
    Ok(Q35SnapshotBench {
        hypervisor: hypervisor.to_owned(),
        cycles,
        snapshot_bytes,
        save_ms: SampleSummary::from_samples(&save_ms)
            .ok_or_else(|| err("save: empty latency samples"))?,
        restore_ms: SampleSummary::from_samples(&restore_ms)
            .ok_or_else(|| err("restore: empty latency samples"))?,
        deterministic,
        mismatched_bytes,
        first_mismatch_offset,
        last_mismatch_offset,
        drift_fields,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn xapic_page(lvt: u32) -> Vec<u8> {
        let mut page = vec![0u8; 4096];
        page[0x30..0x34].copy_from_slice(&0x50014u32.to_le_bytes());
        page[0x320..0x324].copy_from_slice(&lvt.to_le_bytes());
        page[0x380..0x384].copy_from_slice(&0x989680u32.to_le_bytes());
        page[0x3e0..0x3e4].copy_from_slice(&0xbu32.to_le_bytes());
        page
    }

    #[test]
    fn lapic_whitelist_requires_exact_page_and_verified_lvt_vector() {
        let verified = xapic_page(0x20020);
        let spans = lapic_field_spans(&verified);
        let allowed: Vec<(usize, usize, u8)> = spans
            .iter()
            .filter(|(_, _, _, mask)| *mask != 0)
            .map(|(start, end, _, mask)| (*start, *end, *mask))
            .collect();
        assert_eq!(allowed, vec![(0x210, 0x211, 0x01), (0x390, 0x394, 0xFF)]);
        assert_eq!(spans.first().map(|s| s.0), Some(0));
        assert_eq!(spans.last().map(|s| s.1), Some(4096));
        assert!(spans.windows(2).all(|w| w[0].1 == w[1].0));
        let lvt_span = spans
            .iter()
            .find(|s| s.2 == "lapic.lvt_timer")
            .expect("lvt span");
        assert_eq!((lvt_span.0, lvt_span.1, lvt_span.3), (0x320, 0x324, 0));

        let unverified = xapic_page(0x20021);
        assert!(
            lapic_field_spans(&unverified)
                .iter()
                .all(|(_, _, _, mask)| *mask == 0 || *mask == 0xFF)
        );
        assert!(
            lapic_field_spans(&verified[..512])
                .iter()
                .all(|(_, _, _, mask)| *mask == 0)
        );
        assert!(lapic_field_spans(&[]).is_empty());
    }

    #[test]
    fn multi_cycle_offset_merges_use_global_min_and_max() {
        assert_eq!(merge_option_min(Some(9), Some(4)), Some(4));
        assert_eq!(merge_option_min(None, Some(7)), Some(7));
        assert_eq!(merge_option_max(Some(9), Some(14)), Some(14));
        assert_eq!(merge_option_max(Some(3), None), Some(3));
    }
}
