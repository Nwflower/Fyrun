//! PCIe enumeration parity regressions: duplicate slots, full bus-0 scan, BAR bounds.

use fyrun_testkit::x86::{
    Q35_PLATFORM_SLOTS, Q35PciDiffResult, Q35PciExpectation, Q35PciObserved, diff_q35_pci,
    q35_bus0_observed, q35_phase2_expectations,
};
use fyrun_types::VmmError;

const VALID_BARS: [(u8, u64); 6] = [
    (0x03, 0x9100_0000),
    (0x05, 0x9101_0000),
    (0x06, 0x9102_0000),
    (0x07, 0x9103_0000),
    (0x08, 0x9104_0000),
    (0x0a, 0x9105_0000),
];

fn valid_observed() -> Vec<Q35PciObserved> {
    q35_phase2_expectations()
        .into_iter()
        .map(|exp| {
            let base = VALID_BARS
                .iter()
                .find(|(slot, _)| *slot == exp.slot)
                .map(|(_, base)| *base)
                .expect("slot base");
            Q35PciObserved {
                slot: exp.slot,
                vid: exp.vid,
                did: exp.did,
                bar0_gpa: base,
                cmd: 0x0006,
            }
        })
        .collect()
}

fn has(diff: &Q35PciDiffResult, slot: u8, check: &str) -> bool {
    diff.mismatches
        .iter()
        .any(|m| m.slot == slot && m.check == check)
}

#[test]
fn q35_pci_duplicate_slot_rejected() {
    let mut observed = valid_observed();
    let duplicate = observed[0].clone();
    observed.push(duplicate);
    let diff = diff_q35_pci(&q35_phase2_expectations(), &observed);
    assert!(!diff.passed);
    assert!(has(&diff, 0x03, "duplicate_slot"), "{:?}", diff.mismatches);
}

#[test]
fn q35_bus0_scan_skips_platform_and_reports_extra_device() {
    let mut probe = |slot: u8| -> Result<Option<Q35PciObserved>, VmmError> {
        let device = match slot {
            0x00 => Some((0x8086, 0x29c0, 0, 0x0006)),
            0x01 => Some((0x8086, 0x29c1, 0, 0x0006)),
            0x1f => Some((0x8086, 0x2918, 0, 0x0006)),
            0x03 => Some((0x1af4, 0x1041, 0x9100_0000, 0x0006)),
            0x05 => Some((0x1b36, 0x000d, 0x9101_0000, 0x0006)),
            0x06 => Some((0x1af4, 0x1042, 0x9102_0000, 0x0006)),
            0x07 => Some((0x1af4, 0x1059, 0x9103_0000, 0x0006)),
            0x08 => Some((0x1af4, 0x1059, 0x9104_0000, 0x0006)),
            0x0a => Some((0x1b36, 0x0010, 0x9105_0000, 0x0006)),
            0x0b => Some((0x1b36, 0x0010, 0x9106_0000, 0x0006)),
            0x10 => Some((0xffff, 0xffff, 0, 0)),
            _ => None,
        };
        Ok(device.map(|(vid, did, bar0_gpa, cmd)| Q35PciObserved {
            slot,
            vid,
            did,
            bar0_gpa,
            cmd,
        }))
    };
    let observed = q35_bus0_observed(&mut probe).expect("bus 0 scan");
    assert_eq!(observed.len(), 7);
    assert!(
        observed
            .iter()
            .all(|o| !Q35_PLATFORM_SLOTS.contains(&o.slot) && o.vid != 0xffff)
    );
    assert!(observed.iter().any(|o| o.slot == 0x0b));
    let diff = diff_q35_pci(&q35_phase2_expectations(), &observed);
    assert!(!diff.passed);
    assert!(
        has(&diff, 0x0b, "unexpected_device"),
        "{:?}",
        diff.mismatches
    );
}

#[test]
fn q35_pci_bar_size_power_of_two_and_overflow() {
    let mut expected = q35_phase2_expectations();
    expected[0].bar0_size = 0;
    let diff = diff_q35_pci(&expected, &valid_observed());
    assert!(!diff.passed);
    assert!(has(&diff, 0x03, "bar0_size_invalid"));

    let mut expected = q35_phase2_expectations();
    expected[0].bar0_size = 0x3000;
    let diff = diff_q35_pci(&expected, &valid_observed());
    assert!(!diff.passed);
    assert!(has(&diff, 0x03, "bar0_size_invalid"));

    let expected = vec![Q35PciExpectation {
        slot: 0x03,
        vid: 0x1af4,
        did: 0x1041,
        bar0_size: 0x8000,
    }];
    let observed = vec![Q35PciObserved {
        slot: 0x03,
        vid: 0x1af4,
        did: 0x1041,
        bar0_gpa: 0xffff_ffff_ffff_8000,
        cmd: 0x0006,
    }];
    let diff = diff_q35_pci(&expected, &observed);
    assert!(!diff.passed);
    assert!(has(&diff, 0x03, "bar0_overflow"), "{:?}", diff.mismatches);
}

fn two_devices(second_base: u64) -> (Vec<Q35PciExpectation>, Vec<Q35PciObserved>) {
    let expected = vec![
        Q35PciExpectation {
            slot: 0x03,
            vid: 0x1af4,
            did: 0x1041,
            bar0_size: 0x8000,
        },
        Q35PciExpectation {
            slot: 0x05,
            vid: 0x1b36,
            did: 0x000d,
            bar0_size: 0x4000,
        },
    ];
    let observed = vec![
        Q35PciObserved {
            slot: 0x03,
            vid: 0x1af4,
            did: 0x1041,
            bar0_gpa: 0x9100_0000,
            cmd: 0x0006,
        },
        Q35PciObserved {
            slot: 0x05,
            vid: 0x1b36,
            did: 0x000d,
            bar0_gpa: second_base,
            cmd: 0x0006,
        },
    ];
    (expected, observed)
}

#[test]
fn q35_pci_adjacent_and_partial_overlap_intervals() {
    let (expected, observed) = two_devices(0x9100_8000);
    let diff = diff_q35_pci(&expected, &observed);
    assert!(
        diff.passed,
        "adjacent BARs must not overlap: {:?}",
        diff.mismatches
    );

    let (expected, observed) = two_devices(0x9100_4000);
    let diff = diff_q35_pci(&expected, &observed);
    assert!(!diff.passed);
    assert!(has(&diff, 0x03, "bar_overlap"), "{:?}", diff.mismatches);
}
