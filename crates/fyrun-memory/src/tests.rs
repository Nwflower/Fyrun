#![cfg(test)]
use super::*;
use fyrun_types::{Gpa, GuestMemory, MemoryLayout, MemoryProt, SharedPoolSlice};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

#[test]
fn guest_memory_layouts_translation_and_shared_pool_lease_drain() {
    // 1. Exact macOS Q35 (1 GiB hole), Linux default (3 GiB hole), and vmapple ARM64.
    let mac = RamGpaTranslator::new(MemoryLayout::macos_q35(), 4 * MemoryLayout::GIB).expect("mac");
    assert_eq!(mac.low_ram_bytes(), MemoryLayout::GIB);
    assert_eq!(mac.high_ram_bytes(), 3 * MemoryLayout::GIB);
    assert_eq!(mac.translate(Gpa(0), 4096).expect("low"), 0);
    assert!(mac.translate(Gpa(MemoryLayout::GIB - 4), 8).is_err());
    assert!(mac.translate(Gpa(MemoryLayout::GIB), 4).is_err());
    assert!(mac.translate(Gpa(0xE000_0000), 4).is_err());
    assert_eq!(
        mac.translate(Gpa(0x1_0000_0000), 4096).expect("high"),
        MemoryLayout::GIB
    );
    assert!(mac.translate(Gpa(0x1_C000_0000), 4).is_err());
    assert!(mac.address_space_plan().is_ok());

    let linux =
        RamGpaTranslator::new(MemoryLayout::linux_default(), 4 * MemoryLayout::GIB).expect("linux");
    assert_eq!(linux.low_ram_bytes(), 3 * MemoryLayout::GIB);
    assert_eq!(
        linux.translate(Gpa(0xBFFF_F000), 4096).expect("low"),
        0xBFFF_F000
    );
    assert!(linux.translate(Gpa(0xC000_0000), 4).is_err());
    assert_eq!(
        linux.translate(Gpa(0x1_0000_0000), 4096).expect("high"),
        3 * MemoryLayout::GIB
    );

    let arm =
        RamGpaTranslator::new(MemoryLayout::vmapple_arm64(), 8 * MemoryLayout::GIB).expect("arm");
    assert_eq!(arm.low_ram_bytes(), 0);
    assert!(arm.translate(Gpa(0x4000_0000), 4).is_err());
    assert_eq!(arm.translate(Gpa(0x1_0000_0000), 4096).expect("ram"), 0);

    // 2. Live split low/high RAM + atomic u16 + host_slice_info.
    let compact = MemoryLayout {
        low_ram_limit: 64 * 1024,
        pci_mmio32_base: 64 * 1024,
        pci_mmio32_size: 64 * 1024,
        pcie_ecam_base: 128 * 1024,
        pcie_ecam_size: 64 * 1024,
        high_ram_base: 256 * 1024,
    };
    let mem = Arc::new(GuestMemoryManager::new_ram(compact, 128 * 1024).expect("mem"));
    assert_eq!(mem.ram_size(), 128 * 1024);

    mem.write_gpa(Gpa(0x100), b"low-ram").expect("write low");
    mem.write_gpa(Gpa(256 * 1024 + 0x200), b"high-ram")
        .expect("write high");
    let mut out = [0u8; 8];
    mem.read_gpa(Gpa(256 * 1024 + 0x200), &mut out)
        .expect("read high");
    assert_eq!(&out, b"high-ram");
    assert!(mem.read_gpa(Gpa(64 * 1024), &mut out).is_err());

    mem.store_u16_atomic(Gpa(0x402), 0xBEEF).expect("aligned");
    assert_eq!(mem.load_u16_atomic(Gpa(0x402)).expect("load"), 0xBEEF);
    mem.store_u16_atomic(Gpa(0x405), 0xCAFE).expect("unaligned");
    assert_eq!(mem.load_u16_atomic(Gpa(0x405)).expect("load"), 0xCAFE);

    let pinned = mem
        .pin_range(Gpa(256 * 1024 + 0x1000), 4096)
        .expect("pin_range");
    assert_ne!(pinned.host_va(), 0);
    assert_eq!(pinned.len(), 4096);
    assert_eq!(pinned.prot(), MemoryProt::RWX);
    drop(pinned);

    // 3. Shared Pool slice explicit lease-drain test preventing UAF.
    let pool_backing = Arc::new(AlignedBacking::allocate(128 * 1024).expect("pool alloc"));
    let backing = Arc::downgrade(&pool_backing);
    let pool_slice = SharedPoolSlice {
        gpa: Gpa(0x000a_c000_0000),
        length: 128 * 1024,
    };
    let pool_id = mem
        .map_shared_pool_slice(pool_slice, pool_backing, 0, MemoryProt::RW)
        .expect("map shared pool");

    let lease1 = mem.acquire_lease(pool_slice.gpa, 4096).expect("lease1");
    let lease2 = mem
        .acquire_lease(Gpa(pool_slice.gpa.0 + 4096), 4096)
        .expect("lease2");
    lease1.write(0, b"gpu-frame").expect("lease write");
    let mut check = [0u8; 9];
    lease1.read(0, &mut check).expect("lease read");
    assert_eq!(&check, b"gpu-frame");

    let unmap_done = Arc::new(AtomicBool::new(false));
    let unmapper = {
        let (mem, unmap_done) = (Arc::clone(&mem), Arc::clone(&unmap_done));
        std::thread::spawn(move || {
            mem.unmap_region_and_wait(pool_id, Duration::from_secs(5))
                .expect("unmap drained");
            unmap_done.store(true, Ordering::SeqCst);
        })
    };

    std::thread::sleep(Duration::from_millis(40));
    assert!(!unmap_done.load(Ordering::SeqCst));
    assert!(backing.upgrade().is_some());
    assert!(mem.acquire_lease(pool_slice.gpa, 4096).is_err());

    drop(lease1);
    std::thread::sleep(Duration::from_millis(20));
    assert!(!unmap_done.load(Ordering::SeqCst));
    assert!(backing.upgrade().is_some());

    drop(lease2);
    unmapper.join().expect("unmapper joined");
    assert!(unmap_done.load(Ordering::SeqCst));
    assert!(backing.upgrade().is_none());
}
