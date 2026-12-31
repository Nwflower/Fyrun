use super::encode::{put32, table};
use crate::pc::layout::{IOAPIC, LAPIC};

pub(super) fn build(count: u16) -> Vec<u8> {
    let mut t = table(b"APIC", 3, 44 + usize::from(count) * 8 + 12 + 20 + 6);
    put32(&mut t, 36, LAPIC as u32);
    put32(&mut t, 40, 1);
    let mut at = 44;
    for id in 0..count as u8 {
        t[at..at + 8].copy_from_slice(&[0, 8, id, id, 1, 0, 0, 0]);
        at += 8;
    }
    t[at..at + 4].copy_from_slice(&[1, 12, 0, 0]);
    put32(&mut t, at + 4, IOAPIC as u32);
    at += 12;
    for (irq, gsi, flags) in [(0, 2, 0), (9, 9, 0x0d)] {
        t[at..at + 4].copy_from_slice(&[2, 10, 0, irq]);
        put32(&mut t, at + 4, gsi);
        t[at + 8] = flags;
        at += 10;
    }
    // Type 4: Local APIC NMI (all processors, LINT1, edge-triggered active-high).
    t[at..at + 6].copy_from_slice(&[4, 6, 0xff, 0x05, 0x00, 1]);
    t
}
