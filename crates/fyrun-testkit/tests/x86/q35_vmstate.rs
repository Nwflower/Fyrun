//! Field-exact VMState snapshot differential regression tests for `phase3_oracle_q35_diff`.

use std::io::Cursor;
use std::sync::Arc;

use fyrun_testkit::x86::{
    Q35SnapshotSpan, attach_phase2_devices, compare_q35_snapshots, q35_snapshot_spans,
};

struct FrozenClock;

impl fyrun_devices::pc::VirtualClock for FrozenClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

fn mock_snapshot() -> (Vec<u8>, usize) {
    mock_snapshot_with_lapic(&[])
}

fn mock_snapshot_with_lapic(lapic: &[u8]) -> (Vec<u8>, usize) {
    let topology = fyrun_machine_x86::Topology::new(
        fyrun_machine_x86::X86GuestProfile::LinuxGpu
            .blueprint(1)
            .expect("blueprint"),
        4 << 20,
        None,
    )
    .expect("topology");
    let range_count = topology.plan().ranges.len();
    let options = fyrun_machine_x86::PlatformOptions {
        clock: Arc::new(FrozenClock),
        ..Default::default()
    };
    let mut machine = fyrun_machine_x86::Machine::with_platform(
        topology,
        Arc::new(fyrun_hypervisor::MockHypervisorVm::default()),
        fyrun_machine_x86::Boot::Manual,
        options,
    )
    .expect("machine");
    attach_phase2_devices(&mut machine).expect("attach devices");
    if !lapic.is_empty() {
        machine
            .with_cpu(0, |cpu| cpu.set_lapic_state(lapic))
            .expect("set lapic state");
    }
    let mut out = Cursor::new(Vec::new());
    machine.save(&mut out).expect("save");
    machine.close().expect("close");
    (out.into_inner(), range_count)
}

fn xapic_page(lvt: u32) -> Vec<u8> {
    let mut page = vec![0u8; 4096];
    page[0x30..0x34].copy_from_slice(&0x50014u32.to_le_bytes());
    page[0x320..0x324].copy_from_slice(&lvt.to_le_bytes());
    page[0x380..0x384].copy_from_slice(&0x989680u32.to_le_bytes());
    page[0x3e0..0x3e4].copy_from_slice(&0xbu32.to_le_bytes());
    page
}

fn span<'a>(spans: &'a [Q35SnapshotSpan], label: &str) -> &'a Q35SnapshotSpan {
    spans
        .iter()
        .find(|s| s.label == label)
        .unwrap_or_else(|| panic!("missing span {label}"))
}

#[test]
fn q35_snapshot_spans_cover_devices_and_fields() {
    let (snap, range_count) = mock_snapshot();
    let spans = q35_snapshot_spans(&snap, range_count).expect("parse spans");
    for label in [
        "q35.layout",
        "q35.pci",
        "q35.irq",
        "cpu0.regs.rax",
        "cpu0.regs.apic_base",
        "cpu0.msr.tsc",
        "cpu0.msr.0x277",
        "cpu0.xsave_len",
        "q35.ram.0",
    ] {
        span(&spans, label);
    }
    for prefix in [
        "section.nvme.",
        "section.xhci.",
        "section.virtio-net.",
        "section.virtio-blk.",
        "section.virtio-sound-out.",
        "section.virtio-sound-in.",
    ] {
        assert!(
            spans.iter().any(|s| s.label.starts_with(prefix)),
            "missing section {prefix}"
        );
    }
    assert!(
        spans
            .windows(2)
            .all(|w| w[0].end <= w[1].start && w[0].start < w[0].end)
    );
    assert!(spans.iter().all(|s| s.end <= snap.len()));
    let tsc = span(&spans, "cpu0.msr.tsc");
    assert_eq!(tsc.allowed_diff_mask, 0xFF);
    assert_eq!(span(&spans, "q35.pci").allowed_diff_mask, 0);
    assert_eq!(span(&spans, "q35.irq").allowed_diff_mask, 0);
    assert_eq!(span(&spans, "cpu0.regs.rax").allowed_diff_mask, 0);
    assert_eq!(span(&spans, "q35.ram.0").allowed_diff_mask, 0);
}

#[test]
fn q35_lapic_irr_bitmask_and_lvt_vector_validation() {
    let page = xapic_page(0x20020);
    let (snap, range_count) = mock_snapshot_with_lapic(&page);
    let spans = q35_snapshot_spans(&snap, range_count).expect("spans");
    let irr = span(&spans, "cpu0.lapic.irr1_timer_pending");
    assert_eq!(irr.allowed_diff_mask, 0x01);
    let lvt = span(&spans, "cpu0.lapic.lvt_timer");
    assert_eq!(lvt.allowed_diff_mask, 0);
    let timer = span(&spans, "cpu0.lapic.timer_current_count");
    assert_eq!(timer.allowed_diff_mask, 0xFF);

    let mut bit0 = snap.clone();
    bit0[irr.start] = 0x01;
    let cmp = compare_q35_snapshots(&snap, &bit0, range_count, true).expect("bit 0 allowed");
    assert_eq!(cmp.mismatched_bytes, 1);
    assert_eq!(cmp.allowed_timer_bytes, 1);
    assert_eq!(cmp.unexpected_bytes, 0);
    assert_eq!(cmp.fields, vec!["cpu0.lapic.irr1_timer_pending".to_owned()]);
    assert!(compare_q35_snapshots(&snap, &bit0, range_count, false).is_err());

    for value in [0x02u8, 0x80, 0x03] {
        let mut bad = snap.clone();
        bad[irr.start] = value;
        assert!(
            compare_q35_snapshots(&snap, &bad, range_count, true).is_err(),
            "IRR1 value {value:#04x} must be rejected"
        );
    }

    let unverified_page = xapic_page(0x20021);
    let (unverified, unverified_ranges) = mock_snapshot_with_lapic(&unverified_page);
    let unverified_spans = q35_snapshot_spans(&unverified, unverified_ranges).expect("spans");
    let unverified_irr = span(&unverified_spans, "cpu0.lapic.irr1_timer_pending");
    assert_eq!(unverified_irr.allowed_diff_mask, 0);
    let mut unverified_bit0 = unverified.clone();
    unverified_bit0[unverified_irr.start] = 0x01;
    assert!(compare_q35_snapshots(&unverified, &unverified_bit0, unverified_ranges, true).is_err());

    let mut lvt_changed = snap.clone();
    lvt_changed[lvt.start] = 0x21;
    lvt_changed[irr.start] = 0x01;
    assert!(compare_q35_snapshots(&snap, &lvt_changed, range_count, true).is_err());

    let mut lvt_mask_changed = snap.clone();
    lvt_mask_changed[lvt.start + 1] = 0x01;
    assert!(compare_q35_snapshots(&snap, &lvt_mask_changed, range_count, true).is_err());
}

#[test]
fn q35_snapshot_single_byte_corruption_rejected_with_timer_drift_allowed() {
    let (snap, range_count) = mock_snapshot();
    let spans = q35_snapshot_spans(&snap, range_count).expect("parse spans");
    for label in [
        "q35.pci",
        "q35.irq",
        "cpu0.regs.rax",
        "cpu0.msr.0x277",
        "q35.ram.0",
    ] {
        let target = span(&spans, label);
        let mut bad = snap.clone();
        bad[target.start] ^= 0x01;
        let err = compare_q35_snapshots(&snap, &bad, range_count, true)
            .expect_err("corruption must fail even with live timer drift allowed");
        assert!(err.to_string().contains(label), "{err}");
    }
    let device = spans
        .iter()
        .find(|s| s.label.starts_with("section.nvme."))
        .expect("nvme section span");
    let mut bad = snap.clone();
    bad[device.start] ^= 0x01;
    let err = compare_q35_snapshots(&snap, &bad, range_count, true)
        .expect_err("device section corruption must fail");
    assert!(err.to_string().contains("section.nvme."), "{err}");
}

#[test]
fn q35_snapshot_timer_drift_is_whitelisted_only_in_live_mode() {
    let (snap, range_count) = mock_snapshot();
    let spans = q35_snapshot_spans(&snap, range_count).expect("parse spans");
    let tsc = span(&spans, "cpu0.msr.tsc");
    let mut drifted = snap.clone();
    drifted[tsc.start] ^= 0x01;
    let cmp = compare_q35_snapshots(&snap, &drifted, range_count, true)
        .expect("whitelisted TSC drift allowed in live mode");
    assert!(!cmp.exact);
    assert_eq!(cmp.mismatched_bytes, 1);
    assert_eq!(cmp.allowed_timer_bytes, 1);
    assert_eq!(cmp.unexpected_bytes, 0);
    assert_eq!(cmp.fields, vec!["cpu0.msr.tsc".to_owned()]);
    assert_eq!(cmp.first_mismatch_offset, Some(tsc.start));
    assert_eq!(cmp.last_mismatch_offset, Some(tsc.start));
    assert!(compare_q35_snapshots(&snap, &drifted, range_count, false).is_err());
}
