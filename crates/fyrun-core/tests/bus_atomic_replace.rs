//! Readers pin whole snapshots even when replacement reuses both apertures.
use fyrun_core::bus::{BusRegionId, DeviceBus};
use fyrun_types::{BusAccessResult, Gpa, MmioHandler};
use std::sync::{Arc, Barrier};

struct Byte(u8);

impl MmioHandler for Byte {
    fn mmio_read(&self, _: u64, data: &mut [u8]) -> BusAccessResult {
        data.fill(self.0);
        BusAccessResult::Handled
    }

    fn mmio_write(&self, _: u64, _: &[u8]) -> BusAccessResult {
        BusAccessResult::Handled
    }
}

fn pair(value: u8) -> [(Gpa, u64, Arc<dyn MmioHandler>); 2] {
    [
        (Gpa(0x2000), 4096, Arc::new(Byte(value))),
        (Gpa(0x1000), 4096, Arc::new(Byte(value))),
    ]
}

#[test]
fn readers_observe_only_complete_pairs() {
    let bus = DeviceBus::new();
    let mut ids = bus.replace_mmio_set(&[], &pair(0)).unwrap();
    let pinned = bus.snapshot().unwrap();
    assert_eq!(pinned.mmio().entries()[0].id, ids[1]);
    let start = Barrier::new(3);
    std::thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                start.wait();
                for _ in 0..100_000 {
                    let snapshot = bus.snapshot().unwrap();
                    let mut data = [0; 2];
                    for (addr, dst) in [0x1000, 0x2000].into_iter().zip(&mut data) {
                        assert_eq!(
                            snapshot.mmio_read(Gpa(addr), std::slice::from_mut(dst)),
                            BusAccessResult::Handled
                        );
                    }
                    assert_eq!(data, [(snapshot.generation() - 1) as u8; 2]);
                }
            });
        }
        start.wait();
        for n in 1..=10_000 {
            ids = bus.replace_mmio_set(&ids, &pair(n as u8)).unwrap();
        }
    });
    assert_eq!(bus.generation().unwrap(), 10_001);
    assert_eq!(pinned.generation(), 1);
    let mut data = [1];
    assert_eq!(
        pinned.mmio_read(Gpa(0x1000), &mut data),
        BusAccessResult::Handled
    );
    assert_eq!(data, [0]);
    bus.replace_mmio_set(&ids, &[]).unwrap();
    assert!(bus.snapshot().unwrap().mmio().is_empty());
}

#[test]
fn invalid_final_ranges_preserve_snapshot_and_ids() {
    let bus = DeviceBus::new();
    let ids = bus.replace_mmio_set(&[], &pair(1)).unwrap();
    let old = bus.snapshot().unwrap();
    let mut collision = pair(2);
    collision[0].0 = Gpa(0x1800);
    assert!(bus.replace_mmio_set(&ids, &collision).is_err());
    for (base, size) in [(0x1fff, 2), (0, 0), (u64::MAX, 1)] {
        assert!(
            bus.replace_mmio_set(&ids[..1], &[(Gpa(base), size, Arc::new(Byte(2)))])
                .is_err()
        );
        assert!(Arc::ptr_eq(&old, &bus.snapshot().unwrap()));
    }
    bus.replace_mmio_set(&ids, &pair(2)).unwrap();
}

#[test]
fn missing_or_duplicate_removal_cannot_partially_unregister() {
    let bus = DeviceBus::new();
    let ids = bus.replace_mmio_set(&[], &pair(1)).unwrap();
    let old = bus.snapshot().unwrap();
    for missing in [BusRegionId(u64::MAX), ids[0]] {
        assert!(bus.replace_mmio_set(&[ids[0], missing], &[]).is_err());
        assert!(Arc::ptr_eq(&old, &bus.snapshot().unwrap()));
    }
}
