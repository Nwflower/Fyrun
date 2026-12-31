use crate::common::*;
use fyrun_machine_arm64::platform::Arm64Machine;
use fyrun_types::{BusAccessResult, Gpa, GuestMemory, MmioHandler};
use std::sync::Arc;

struct FixedMmio;

impl MmioHandler for FixedMmio {
    fn mmio_read(&self, _offset: u64, data: &mut [u8]) -> BusAccessResult {
        data.fill(0x5a);
        BusAccessResult::Handled
    }
    fn mmio_write(&self, _offset: u64, _data: &[u8]) -> BusAccessResult {
        BusAccessResult::Handled
    }
}

const BLK_SLOT: u8 = 0x06;
const BLK_BAR0: u64 = PCI_MMIO_PA + 0x10_0000;
const COMMON: u64 = 0;
const NOTIFY: u64 = 0x1000;
const ISR: u64 = 0x2000;
const DESC_PA: u64 = DATA_PA + 0x10000;
const AVAIL_PA: u64 = DATA_PA + 0x11000;
const USED_PA: u64 = DATA_PA + 0x12000;
const REQ_PA: u64 = DATA_PA + 0x13000;
const STATUS_PA: u64 = DATA_PA + 0x13100;
const IO_BUF_PA: u64 = DATA_PA + 0x14000;

fn gic_host_enable(machine: &mut Arm64Machine) {
    machine.write_u32(GICD_CTLR, 0x32).unwrap();
    machine.write_u32(GICD_BASE + 0x84, 0xffff_ffff).unwrap();
    machine.write_u32(GICD_BASE + 0x88, 0xffff_ffff).unwrap();
    machine.write_u32(GICD_ISENABLER1, 0xffff_ffff).unwrap();
    machine.write_u32(GICD_BASE + 0x108, 0xffff_ffff).unwrap();
    machine.write_u32(GICR0_WAKER, 0).unwrap();
    machine.write_u32(GICR0_CTLR, 1).unwrap();
    machine.write_u32(GICR0_IGROUPR0, 0xffff_ffff).unwrap();
    machine.write_u32(GICR0_ISENABLER0, 0x4800_000f).unwrap();
    machine.gic().sysreg_write(0, ICC_PMR_EL1, 0xf8).unwrap();
    machine.gic().sysreg_write(0, ICC_IGRPEN1_EL1, 1).unwrap();
}

fn setup_virtio_blk(machine: &mut Arm64Machine) {
    machine
        .write_u32(ecam(BLK_SLOT, 0, 0x10), BLK_BAR0 as u32)
        .unwrap();
    machine.write_u16(ecam(BLK_SLOT, 0, 0x04), 0x0006).unwrap();
    let mut req = [0u8; 16];
    req[0..4].copy_from_slice(&0u32.to_le_bytes());
    req[8..16].copy_from_slice(&0u64.to_le_bytes());
    machine.memory().write_gpa(Gpa(REQ_PA), &req).unwrap();
    let mut desc = Vec::new();
    for (addr, len, flags, next) in [
        (REQ_PA, 16u32, 1u16, 1u16),
        (IO_BUF_PA, 512, 3, 2),
        (STATUS_PA, 1, 2, 0),
    ] {
        desc.extend_from_slice(&addr.to_le_bytes());
        desc.extend_from_slice(&len.to_le_bytes());
        desc.extend_from_slice(&flags.to_le_bytes());
        desc.extend_from_slice(&next.to_le_bytes());
    }
    machine.memory().write_gpa(Gpa(DESC_PA), &desc).unwrap();
    let mut avail = vec![0u8; 64];
    avail[2..4].copy_from_slice(&1u16.to_le_bytes());
    avail[4..6].copy_from_slice(&0u16.to_le_bytes());
    machine.memory().write_gpa(Gpa(AVAIL_PA), &avail).unwrap();
    let common = BLK_BAR0 + COMMON;
    machine.write_u8(common + 20, 1).unwrap();
    machine.write_u8(common + 20, 3).unwrap();
    machine.write_u32(common, 0).unwrap();
    let feat_lo = machine.read_u32(common + 4).unwrap();
    machine.write_u32(common + 8, 0).unwrap();
    machine.write_u32(common + 12, feat_lo).unwrap();
    machine.write_u32(common, 1).unwrap();
    let feat_hi = machine.read_u32(common + 4).unwrap();
    machine.write_u32(common + 8, 1).unwrap();
    machine.write_u32(common + 12, feat_hi).unwrap();
    machine.write_u8(common + 20, 11).unwrap();
    machine.write_u16(common + 22, 0).unwrap();
    machine.write_u16(common + 24, 4).unwrap();
    machine.write_u16(common + 26, 0).unwrap();
    machine.write_u64(common + 32, DESC_PA).unwrap();
    machine.write_u64(common + 40, AVAIL_PA).unwrap();
    machine.write_u64(common + 48, USED_PA).unwrap();
    machine.write_u16(common + 28, 1).unwrap();
    machine.write_u8(common + 20, 15).unwrap();
    machine.write_u16(BLK_BAR0 + NOTIFY, 0).unwrap();
}

#[test]
fn pl031_one_shot_alarm_does_not_refire_after_icr() {
    let mut machine = build_machine(TEST_RAM_MIB, 1);
    gic_host_enable(&mut machine);
    machine.write_u32(RTC_BASE + 0x08, 1000).unwrap();
    machine.write_u32(RTC_BASE + 0x04, 1001).unwrap();
    machine.write_u32(RTC_IMSC, 1).unwrap();
    machine.advance_time(24_000_000).unwrap();
    assert_eq!(machine.read_u32(RTC_DR).unwrap(), 1001);
    assert_ne!(machine.read_u32(RTC_RIS).unwrap() & 1, 0);
    assert_eq!(machine.gic().pending_irq(0).unwrap(), Some(34));
    machine.write_u32(RTC_ICR, 1).unwrap();
    assert_eq!(machine.read_u32(RTC_RIS).unwrap() & 1, 0);
    assert_eq!(machine.gic().pending_irq(0).unwrap(), None);
    machine.advance_time(24_000_000).unwrap();
    assert_eq!(machine.read_u32(RTC_DR).unwrap(), 1002);
    assert_eq!(machine.read_u32(RTC_RIS).unwrap() & 1, 0);
    assert_eq!(machine.gic().pending_irq(0).unwrap(), None);
}

#[test]
fn pl031_mr_zero_wraparound_and_snapshot_disarmed_state() {
    let mut machine = build_machine(TEST_RAM_MIB, 1);
    gic_host_enable(&mut machine);
    machine.write_u32(RTC_BASE + 0x08, 0xffff_ffff).unwrap();
    machine.write_u32(RTC_BASE + 0x04, 0).unwrap();
    machine.write_u32(RTC_IMSC, 1).unwrap();
    assert_eq!(machine.gic().pending_irq(0).unwrap(), None);
    machine.advance_time(24_000_000).unwrap();
    assert_eq!(machine.read_u32(RTC_DR).unwrap(), 0);
    assert_ne!(machine.read_u32(RTC_RIS).unwrap() & 1, 0);
    assert_eq!(machine.gic().pending_irq(0).unwrap(), Some(34));
    machine.write_u32(RTC_ICR, 1).unwrap();
    let cpu = machine.initial_cpu_state();
    let snapshot = machine.save_vmstate(&cpu).unwrap();
    let restored = machine.restore_vmstate(&snapshot).unwrap();
    assert_eq!(restored, cpu);
    assert_eq!(machine.read_u32(RTC_RIS).unwrap() & 1, 0);
    machine.advance_time(24_000_000).unwrap();
    assert_eq!(machine.read_u32(RTC_RIS).unwrap() & 1, 0);
    assert_eq!(machine.gic().pending_irq(0).unwrap(), None);
    let counter = machine.read_u32(RTC_DR).unwrap();
    machine
        .write_u32(RTC_BASE + 0x04, counter.wrapping_add(1))
        .unwrap();
    machine.advance_time(24_000_000).unwrap();
    assert_ne!(machine.read_u32(RTC_RIS).unwrap() & 1, 0);
    assert_eq!(machine.gic().pending_irq(0).unwrap(), Some(34));
}

#[test]
fn pci_bar_write_does_not_touch_virtio_pci_cfg_isr() {
    let mut machine = build_machine(TEST_RAM_MIB, 1);
    gic_host_enable(&mut machine);
    setup_virtio_blk(&mut machine);
    assert_eq!(machine.gic().pending_irq(0).unwrap(), Some(88));
    machine.write_u32(ecam(BLK_SLOT, 0, 0x98), 0).unwrap();
    machine.write_u32(ecam(BLK_SLOT, 0, 0x9c), 0x2000).unwrap();
    machine.write_u32(ecam(BLK_SLOT, 0, 0xa0), 1).unwrap();
    machine.write_u32(ecam(0x0a, 0, 0x10), 0x5020_0000).unwrap();
    machine.write_u16(ecam(0x0a, 0, 0x04), 0x0006).unwrap();
    assert_eq!(machine.gic().pending_irq(0).unwrap(), Some(88));
    assert_eq!(machine.read_u8(BLK_BAR0 + ISR).unwrap(), 1);
    assert_eq!(machine.read_u8(BLK_BAR0 + ISR).unwrap(), 0);
}

#[test]
fn vmstate_save_succeeds_with_paused_virtio_pci_cfg_window() {
    let mut machine = build_machine(TEST_RAM_MIB, 1);
    machine
        .write_u32(ecam(BLK_SLOT, 0, 0x10), BLK_BAR0 as u32)
        .unwrap();
    machine.write_u16(ecam(BLK_SLOT, 0, 0x04), 0x0006).unwrap();
    machine.write_u32(ecam(BLK_SLOT, 0, 0x98), 0).unwrap();
    machine.write_u32(ecam(BLK_SLOT, 0, 0x9c), 0x2000).unwrap();
    machine.write_u32(ecam(BLK_SLOT, 0, 0xa0), 1).unwrap();
    let cpu = machine.initial_cpu_state();
    let snapshot = machine.save_vmstate(&cpu).unwrap();
    assert!(!snapshot.is_empty());
    let restored = machine.restore_vmstate(&snapshot).unwrap();
    assert_eq!(restored, cpu);
    assert_eq!(machine.save_vmstate(&restored).unwrap(), snapshot);
}

#[test]
fn pci_restore_swapped_bars_uses_two_phase_swap() {
    let mut machine = build_machine(TEST_RAM_MIB, 1);
    machine.write_u32(ecam(0x06, 0, 0x10), 0x5010_0000).unwrap();
    machine.write_u16(ecam(0x06, 0, 0x04), 0x0006).unwrap();
    machine.write_u32(ecam(0x0a, 0, 0x10), 0x5020_0000).unwrap();
    machine.write_u16(ecam(0x0a, 0, 0x04), 0x0006).unwrap();
    let cpu = machine.initial_cpu_state();
    let snapshot = machine.save_vmstate(&cpu).unwrap();
    machine.write_u32(ecam(0x0a, 0, 0x10), 0x5030_0000).unwrap();
    machine.write_u32(ecam(0x06, 0, 0x10), 0x5020_0000).unwrap();
    machine.write_u32(ecam(0x0a, 0, 0x10), 0x5010_0000).unwrap();
    assert_eq!(
        machine.read_u32(ecam(0x06, 0, 0x10)).unwrap() & !0x7fff,
        0x5020_0000
    );
    assert_eq!(
        machine.read_u32(ecam(0x0a, 0, 0x10)).unwrap() & !0x3fff,
        0x5010_0000
    );
    let restored = machine.restore_vmstate(&snapshot).unwrap();
    assert_eq!(restored, cpu);
    assert_eq!(
        machine.read_u32(ecam(0x06, 0, 0x10)).unwrap() & !0x7fff,
        0x5010_0000
    );
    assert_eq!(
        machine.read_u32(ecam(0x0a, 0, 0x10)).unwrap() & !0x3fff,
        0x5020_0000
    );
    assert!(machine.read_u32(0x5010_0000).is_ok());
    assert!(machine.read_u32(0x5020_0000).is_ok());
    assert_eq!(machine.save_vmstate(&restored).unwrap(), snapshot);
}

#[test]
fn pci_restore_conflict_rolls_back_live_bar_and_bus_mappings() {
    let mut machine = build_machine(TEST_RAM_MIB, 1);
    machine
        .write_u32(ecam(BLK_SLOT, 0, 0x10), 0x5010_0000)
        .unwrap();
    machine.write_u16(ecam(BLK_SLOT, 0, 0x04), 0x0006).unwrap();
    let cpu = machine.initial_cpu_state();
    let target = machine.save_vmstate(&cpu).unwrap();
    machine
        .write_u32(ecam(BLK_SLOT, 0, 0x10), 0x5020_0000)
        .unwrap();
    assert!(machine.read_u32(0x5020_0000).is_ok());
    machine
        .bus()
        .register_mmio(Gpa(0x5010_0000), 0x8000, Arc::new(FixedMmio))
        .unwrap();
    let live_before = machine.save_vmstate(&cpu).unwrap();
    assert!(machine.restore_vmstate(&target).is_err());
    assert_eq!(
        machine.read_u32(ecam(BLK_SLOT, 0, 0x10)).unwrap() & !0x7fff,
        0x5020_0000
    );
    assert!(machine.read_u32(0x5020_0000).is_ok());
    assert_eq!(machine.read_u32(0x5010_0000).unwrap(), 0x5a5a_5a5a);
    assert_eq!(machine.save_vmstate(&cpu).unwrap(), live_before);
}

fn read_u32_at(bytes: &[u8], pos: &mut usize) -> usize {
    let value = u32::from_le_bytes(bytes[*pos..*pos + 4].try_into().unwrap()) as usize;
    *pos += 4;
    value
}

fn read_u64_at(bytes: &[u8], pos: &mut usize) -> usize {
    let value = u64::from_le_bytes(bytes[*pos..*pos + 8].try_into().unwrap()) as usize;
    *pos += 8;
    value
}

fn move_section_before(bytes: &[u8], moved: &str, before: &str) -> Vec<u8> {
    let mut pos = 8;
    let header_len = read_u32_at(bytes, &mut pos);
    pos += header_len;
    let count = read_u32_at(bytes, &mut pos);
    let prefix_end = pos;
    let mut sections: Vec<(String, &[u8])> = Vec::new();
    for _ in 0..count {
        let start = pos;
        let kind_len = read_u32_at(bytes, &mut pos);
        let kind = std::str::from_utf8(&bytes[pos..pos + kind_len])
            .unwrap()
            .to_owned();
        pos += kind_len;
        let instance_len = read_u32_at(bytes, &mut pos);
        pos += instance_len;
        let _state_version = read_u32_at(bytes, &mut pos);
        let payload_len = read_u64_at(bytes, &mut pos);
        pos += payload_len;
        sections.push((kind, &bytes[start..pos]));
    }
    assert_eq!(&bytes[pos..], b"RVMMSEND");
    let moved_idx = sections.iter().position(|(k, _)| k == moved).unwrap();
    let before_idx = sections.iter().position(|(k, _)| k == before).unwrap();
    let mut order: Vec<usize> = (0..sections.len()).collect();
    let moved_section = order.remove(moved_idx);
    let insert_at = order.iter().position(|&i| i == before_idx).unwrap();
    order.insert(insert_at, moved_section);
    let mut out = Vec::with_capacity(bytes.len());
    out.extend_from_slice(&bytes[..prefix_end]);
    for idx in order {
        out.extend_from_slice(sections[idx].1);
    }
    out.extend_from_slice(b"RVMMSEND");
    out
}

#[test]
fn pci_restore_reordered_pci_section_conflict_rolls_back() {
    let mut machine = build_machine(TEST_RAM_MIB, 1);
    machine
        .write_u32(ecam(BLK_SLOT, 0, 0x10), 0x5010_0000)
        .unwrap();
    machine.write_u16(ecam(BLK_SLOT, 0, 0x04), 0x0006).unwrap();
    let cpu = machine.initial_cpu_state();
    let target = machine.save_vmstate(&cpu).unwrap();
    let reordered = move_section_before(&target, "vmapple-pci-host", "virtio-blk");
    assert_ne!(reordered, target);
    machine
        .write_u32(ecam(BLK_SLOT, 0, 0x10), 0x5020_0000)
        .unwrap();
    let live_bar = machine.read_u32(ecam(BLK_SLOT, 0, 0x10)).unwrap();
    assert_eq!(live_bar & !0x7fff, 0x5020_0000);
    machine
        .bus()
        .register_mmio(Gpa(0x5010_0000), 0x8000, Arc::new(FixedMmio))
        .unwrap();
    let live_before = machine.save_vmstate(&cpu).unwrap();
    assert!(machine.restore_vmstate(&reordered).is_err());
    assert_eq!(machine.read_u32(ecam(BLK_SLOT, 0, 0x10)).unwrap(), live_bar);
    assert_ne!(machine.read_u32(0x5020_0000).unwrap(), 0x5a5a_5a5a);
    assert_eq!(machine.read_u32(0x5010_0000).unwrap(), 0x5a5a_5a5a);
    assert_eq!(machine.save_vmstate(&cpu).unwrap(), live_before);
}
