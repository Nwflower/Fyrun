use fyrun_host::{DualMappedCodeRegion, HOST_PAGE_SIZE};

#[test]
fn checked_publication_ranges() {
    let mut arena = DualMappedCodeRegion::new(HOST_PAGE_SIZE).unwrap();
    for (offset, len) in [
        (HOST_PAGE_SIZE, 1),
        (HOST_PAGE_SIZE + 1, 0),
        (usize::MAX, 2),
        (1, usize::MAX),
    ] {
        assert!(arena.flush_instruction_cache(offset, len).is_err());
    }
    assert!(arena.write_code(usize::MAX, &[0xc3]).is_err());
    assert!(arena.write_code(HOST_PAGE_SIZE, &[0xc3]).is_err());
    arena.flush_instruction_cache(HOST_PAGE_SIZE, 0).unwrap();
    arena.write_code(HOST_PAGE_SIZE - 1, &[0xc3]).unwrap();
}

#[cfg(target_arch = "x86_64")]
#[test]
fn execute_then_patch_immediate_through_rw_alias() {
    let mut arena = DualMappedCodeRegion::new(HOST_PAGE_SIZE).unwrap();
    let entry = arena.write_code(32, &[0xb8, 42, 0, 0, 0, 0xc3]).unwrap();
    assert_ne!(entry, arena.rw_ptr().wrapping_add(32).cast_const());
    // SAFETY: mov eax,imm32; ret is a leaf on both x64 C ABIs. The arena
    // outlives both invocations and the four-byte patch runs between calls.
    let f: extern "C" fn() -> u32 = unsafe { std::mem::transmute(entry) };
    assert_eq!(f(), 42);
    arena.write_code(33, &0xdeadbeefu32.to_le_bytes()).unwrap();
    arena.flush_instruction_cache(33, 4).unwrap();
    assert_eq!(f(), 0xdeadbeef);
}
