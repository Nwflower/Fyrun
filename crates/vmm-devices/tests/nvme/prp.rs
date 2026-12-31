use vmm_contracts::{Gpa, GuestMemory, MemoryLayout};
use vmm_core::memory::GuestMemoryManager;
use vmm_devices::nvme::{
    Status,
    prp::{read_from_prp, write_to_prp},
};

const PAGE: usize = 4096;

#[test]
fn last_list_slot_is_data_at_512_and_a_link_at_513() {
    let mem = GuestMemoryManager::new_ram(MemoryLayout::linux_default(), 4 << 20).unwrap();
    let mut pointers = [0u64; 512];
    for (i, ptr) in pointers.iter_mut().enumerate() {
        *ptr = (i as u64 + 5) * 4096;
    }
    let payload: Vec<_> = (0..514 * PAGE).map(|i| (i % 251) as u8).collect();
    for entries in [512, 513] {
        if entries == 513 {
            let next = [pointers[511], pointers[511] + 4096];
            mem.write_gpa(Gpa(0x2000), next.map(u64::to_le_bytes).as_flattened())
                .unwrap();
            pointers[511] = 0x2000;
        }
        mem.write_gpa(Gpa(0x1000), pointers.map(u64::to_le_bytes).as_flattened())
            .unwrap();
        let data = &payload[..(entries + 1) * PAGE];
        write_to_prp(&mem, 0x4000, 0x1000, data).unwrap();
        let mut out = vec![0; data.len()];
        mem.read_gpa(Gpa(0x4000), &mut out).unwrap();
        assert_eq!(out.as_slice(), data);
        out.fill(0);
        read_from_prp(&mem, 0x4000, 0x1000, &mut out).unwrap();
        assert_eq!(out.as_slice(), data);
    }
}

#[test]
fn malformed_chains_fail_before_scatter() {
    let mem = GuestMemoryManager::new_ram(MemoryLayout::linux_default(), 65536).unwrap();
    let payload = [42; 3 * PAGE];
    mem.write_gpa(Gpa(0x1ff8), &0x1000u64.to_le_bytes())
        .unwrap();
    for (ptr, status) in [
        (0x1ff8, Status::InvalidField), // link back to current list
        (0x1ff9, Status::PrpOffset),
        (0x10000, Status::DataTransfer),
        (u64::MAX - 7, Status::DataTransfer),
    ] {
        assert_eq!(write_to_prp(&mem, 0x3000, ptr, &payload), Err(status));
    }
    mem.write_gpa(Gpa(0x1008), &0x5001u64.to_le_bytes())
        .unwrap();
    assert_eq!(
        write_to_prp(&mem, 0x3000, 0x1000, &payload),
        Err(Status::PrpOffset)
    );
    assert_eq!(
        write_to_prp(&mem, 0x3000, 0x2001, &payload[..PAGE + 1]),
        Err(Status::PrpOffset)
    );
    assert_eq!(mem.load_u16_atomic(Gpa(0x3000)).unwrap(), 0);
    assert_eq!(
        write_to_prp(&mem, 0x3001, 0x1000, &vec![0; 4096 * PAGE]),
        Err(Status::InvalidField)
    );
}
