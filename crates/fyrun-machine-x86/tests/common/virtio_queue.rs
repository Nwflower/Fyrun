use super::{base, map, write};
use fyrun_devices::{PciSlot, virtio::NOTIFY};
use fyrun_machine_x86::Machine;
use fyrun_types::{BusAccessResult::Handled, Gpa};
use std::time::{Duration, Instant};

pub(crate) fn put(m: &Machine, addr: u64, data: &[u8]) {
    assert_eq!(m.bus().mmio_write(Gpa(addr), data), Handled, "{addr:#x}");
}
pub(crate) fn desc(slot: PciSlot) -> u64 {
    0x10000 + 0x2000 * slot as u64
}

pub fn setup(m: &Machine, slot: PciSlot, features: u32, queues: u16) {
    map(m, slot);
    let bar = base(slot);
    for status in [1, 3] {
        put(m, bar + 20, &[status]);
    }
    write(m, bar + 8, 0);
    write(m, bar + 12, features);
    write(m, bar + 8, 1);
    write(m, bar + 12, 1);
    put(m, bar + 20, &[11]);
    for q in 0..queues {
        let d = desc(slot) + u64::from(q) * 0x1000;
        put(m, bar + 22, &q.to_le_bytes());
        put(m, bar + 24, &8u16.to_le_bytes());
        for (off, addr) in [(32, d), (40, d + 0x400), (48, d + 0x800)] {
            put(m, bar + off, &addr.to_le_bytes());
        }
        put(m, bar + 28, &1u16.to_le_bytes());
    }
    put(m, bar + 20, &[15]);
}

pub(crate) fn submit(m: &Machine, slot: PciSlot, q: u16, heads: &[u16]) {
    let mem = m.memory();
    let d = desc(slot) + u64::from(q) * 0x1000;
    let mut n = mem.load_u16_atomic(Gpa(d + 0x402)).unwrap();
    for head in heads {
        mem.write_gpa(Gpa(d + 0x404 + 2 * u64::from(n % 8)), &head.to_le_bytes())
            .unwrap();
        n += 1;
    }
    mem.store_u16_atomic(Gpa(d + 0x402), n).unwrap();
    put(m, base(slot) + NOTIFY + 4 * u64::from(q), &q.to_le_bytes());
    let start = Instant::now();
    while mem.load_u16_atomic(Gpa(d + 0x802)).unwrap() != n {
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "timeout waiting for {slot:?}"
        );
        std::thread::yield_now();
    }
}
