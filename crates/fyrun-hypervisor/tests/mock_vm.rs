use fyrun_hypervisor::{HypervisorVm, MockHypervisorVm};
use fyrun_types::{
    DoorbellMatch, Gpa, HostMapping, HostRegionKind, IoDirection, MappingToken, MemoryProt,
    MmioAccess, MsiMessage, NotifierHandle, VmmError,
};

const PAGE: u64 = 4096;

#[repr(C, align(4096))]
struct Page([u8; 4096]);

struct Memory {
    vm: MockHypervisorVm,
    // Fields drop in declaration order, so backing outlives the partition.
    backing: Vec<Page>,
}

impl Memory {
    fn new(pages: usize) -> Self {
        Self {
            vm: MockHypervisorVm::default(),
            backing: (0..pages).map(|_| Page([0; 4096])).collect(),
        }
    }

    fn map(&self, base: u64, len: u64, track_dirty: bool) -> Result<MappingToken, VmmError> {
        assert!(len <= self.backing.len() as u64 * PAGE);
        let mapping = HostMapping {
            host_ptr: self.backing.as_ptr().addr(),
            byte_len: len,
            backing: HostRegionKind::Anonymous,
            backing_offset: 0,
            prot: MemoryProt::RWX,
            track_dirty,
        };
        // SAFETY: The aligned allocation remains pinned until VM drop. The mock
        // only records GPA ranges, so aliasing test mappings never access bytes.
        unsafe { self.vm.map_region(Gpa(base), mapping) }
    }
}

#[test]
fn mappings_reject_overlap_overflow_and_stale_tokens() -> Result<(), VmmError> {
    let memory = Memory::new(4);
    let vm = &memory.vm;
    let token = memory.map(PAGE, 2 * PAGE, true)?;
    for (base, len) in [
        (0, 0),
        (1, PAGE),
        (0, PAGE - 1),
        (u64::MAX - PAGE + 1, PAGE),
        (0, 2 * PAGE),
        (PAGE, PAGE),
        (2 * PAGE, 2 * PAGE),
        (0, 4 * PAGE),
    ] {
        assert!(matches!(
            memory.map(base, len, true),
            Err(VmmError::MemoryMap(_))
        ));
    }
    let left = memory.map(0, PAGE, false)?;
    let right = memory.map(3 * PAGE, PAGE, false)?;
    vm.prefault_region(token, 0, 2 * PAGE)?;
    assert!(vm.query_dirty_bitmap(left, 0, PAGE, &mut [0]).is_err());
    assert!(vm.mark_dirty(right, 0, PAGE).is_err());
    vm.unmap_region(token)?;
    assert!(vm.unmap_region(token).is_err());
    assert!(vm.prefault_region(token, 0, PAGE).is_err());
    assert!(vm.query_dirty_bitmap(token, 0, PAGE, &mut [0]).is_err());
    assert_ne!(memory.map(PAGE, 2 * PAGE, true)?, token);
    Ok(())
}

#[test]
fn dirty_log_clears_only_the_requested_pages_after_a_successful_read() -> Result<(), VmmError> {
    let memory = Memory::new(67);
    let vm = &memory.vm;
    let token = memory.map(0, 67 * PAGE, true)?;
    let mut bits = [u64::MAX; 3];
    vm.query_dirty_bitmap(token, PAGE, PAGE, &mut bits)?;
    assert_eq!(bits, [0, u64::MAX, u64::MAX]);
    vm.mark_dirty(token, 0, 2 * PAGE)?;
    vm.mark_dirty(token, 64 * PAGE, 3 * PAGE)?;
    for (offset, len) in [
        (0, 0),
        (1, PAGE),
        (0, 1),
        (67 * PAGE, PAGE),
        (u64::MAX - PAGE + 1, PAGE),
    ] {
        assert!(vm.prefault_region(token, offset, len).is_err());
        assert!(vm.mark_dirty(token, offset, len).is_err());
        assert!(
            vm.query_dirty_bitmap(token, offset, len, &mut bits)
                .is_err()
        );
    }
    assert!(
        vm.query_dirty_bitmap(token, PAGE, 65 * PAGE, &mut bits[..1])
            .is_err()
    );
    assert_eq!(bits, [0, u64::MAX, u64::MAX]);
    vm.query_dirty_bitmap(token, PAGE, 65 * PAGE, &mut bits)?;
    assert_eq!(bits, [1 | (1 << 63), 1, u64::MAX]);
    vm.query_dirty_bitmap(token, 0, 67 * PAGE, &mut bits)?;
    assert_eq!(bits, [1, 4, u64::MAX]);
    vm.query_dirty_bitmap(token, 0, 67 * PAGE, &mut bits)?;
    assert_eq!(bits, [0, 0, u64::MAX]);
    Ok(())
}

#[test]
fn doorbells_match_only_matching_writes_until_unregistered() -> Result<(), VmmError> {
    let vm = MockHypervisorVm::default();
    let exact = NotifierHandle::Mock(42);
    let wildcard = NotifierHandle::Mock(7);
    let desc = DoorbellMatch {
        gpa: Gpa(PAGE),
        length: 4,
        match_value: Some(5),
    };
    let first = vm.register_doorbell(desc, exact)?.unwrap();
    let second = vm
        .register_doorbell(
            DoorbellMatch {
                length: 0,
                match_value: None,
                ..desc
            },
            wildcard,
        )?
        .unwrap();
    let write = MmioAccess {
        gpa: desc.gpa,
        size: 4,
        direction: IoDirection::Write,
        data: 0x1_0000_0005,
        instruction_len: 3,
    };
    assert_eq!(vm.matching_doorbells(write)?, [exact, wildcard]);
    for access in [
        MmioAccess { size: 2, ..write },
        MmioAccess { data: 6, ..write },
    ] {
        assert_eq!(vm.matching_doorbells(access)?, [wildcard]);
    }
    for access in [
        MmioAccess {
            direction: IoDirection::Read,
            ..write
        },
        MmioAccess {
            gpa: Gpa(0),
            ..write
        },
    ] {
        assert!(vm.matching_doorbells(access)?.is_empty());
    }
    vm.unregister_doorbell(first)?;
    assert!(vm.unregister_doorbell(first).is_err());
    assert_eq!(vm.matching_doorbells(write)?, [wildcard]);
    vm.unregister_doorbell(second)?;
    assert!(vm.matching_doorbells(write)?.is_empty());
    for length in [0, 1, 3, 9] {
        let invalid = DoorbellMatch {
            length,
            match_value: Some(256),
            ..desc
        };
        assert!(vm.register_doorbell(invalid, exact).is_err());
    }
    Ok(())
}

#[test]
fn msi_delivery_is_ordered_and_irqfd_tokens_are_single_use() -> Result<(), VmmError> {
    let vm = MockHypervisorVm::default();
    let token = vm.register_irqfd(3, NotifierHandle::Mock(9))?.unwrap();
    let first = MsiMessage {
        address: 0xfee0_0000,
        data: 55,
    };
    let second = MsiMessage { data: 56, ..first };
    vm.signal_msi(first)?;
    vm.signal_msi(second)?;
    assert_eq!(vm.take_msi()?, [first, second]);
    assert!(vm.take_msi()?.is_empty());
    vm.unregister_irqfd(token)?;
    assert!(vm.unregister_irqfd(token).is_err());
    Ok(())
}
