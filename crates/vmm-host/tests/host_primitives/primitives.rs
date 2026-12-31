//! Integration tests proving real OS Section/`memfd` sharing, W^X dual mapping, cross-thread
//! `HostEvent` wakeups, and Win10 `P009`-safe process hints.

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use vmm_contracts::{HostRegionKind, MemoryProt, NotifierHandle};
use vmm_host::{
    DualMappedCodeRegion, HOST_PAGE_SIZE, HostEvent, SharedRegion, WaitOutcome,
    apply_vmm_process_hints,
};

#[test]
fn shared_region_rejects_invalid_sizes_and_ranges() {
    assert!(SharedRegion::new(0).is_err());
    assert!(SharedRegion::new(HOST_PAGE_SIZE + 1).is_err());

    let region = SharedRegion::new(2 * HOST_PAGE_SIZE).expect("allocate 2-page SharedRegion");
    assert!(region.map_secondary_view(0, 0).is_err());
    assert!(region.map_secondary_view(1, HOST_PAGE_SIZE).is_err());
    assert!(region.map_secondary_view(0, HOST_PAGE_SIZE + 1).is_err());
    assert!(
        region
            .map_secondary_view(HOST_PAGE_SIZE as u64, 2 * HOST_PAGE_SIZE)
            .is_err()
    );
}

#[test]
fn shared_region_secondary_view_aliasing_and_host_mapping() {
    let region_len = 32 * HOST_PAGE_SIZE; // 128 KiB to test both 4 KiB and 64 KiB offsets
    let region = SharedRegion::new(region_len).expect("allocate 128 KiB SharedRegion");
    assert_eq!(region.len(), region_len);
    assert!(!region.is_empty());

    match region.region_kind() {
        #[cfg(all(windows, target_arch = "x86_64"))]
        HostRegionKind::WindowsSection { raw_handle } => assert_ne!(raw_handle, 0),
        #[cfg(target_os = "linux")]
        HostRegionKind::LinuxMemfd { raw_fd } => assert!(raw_fd >= 0),
        other => panic!("unexpected HostRegionKind for active host: {other:?}"),
    }

    let mapping = region.as_host_mapping(MemoryProt::RWX, true);
    assert_eq!(mapping.host_ptr, region.as_ptr() as usize);
    assert_eq!(mapping.byte_len, region_len as u64);
    assert_eq!(mapping.backing, region.region_kind());
    assert_eq!(mapping.backing_offset, 0);
    assert_eq!(mapping.prot, MemoryProt::RWX);
    assert!(mapping.track_dirty);

    let slice = region
        .region_slice(HOST_PAGE_SIZE as u64, HOST_PAGE_SIZE)
        .expect("validated HostRegionSlice");
    assert_eq!(slice.kind, region.region_kind());
    assert_eq!(slice.byte_offset, HOST_PAGE_SIZE as u64);
    assert_eq!(slice.byte_len, HOST_PAGE_SIZE as u64);

    // Secondary view at offset 0 must have a distinct VA aliasing the exact same physical pages.
    let view0 = region
        .map_secondary_view(0, HOST_PAGE_SIZE)
        .expect("map secondary view at offset 0");
    assert_ne!(view0.as_ptr(), region.as_ptr());
    assert_eq!(view0.len(), HOST_PAGE_SIZE);

    let pattern_a: [u8; 16] = *b"FYRUN-SHM-000001";
    let mut readback = [0u8; 16];
    // SAFETY: Both `region` and `view0` are valid mappings of at least `HOST_PAGE_SIZE` bytes.
    unsafe {
        std::ptr::copy_nonoverlapping(pattern_a.as_ptr(), region.as_ptr(), pattern_a.len());
        std::ptr::copy_nonoverlapping(view0.as_ptr(), readback.as_mut_ptr(), readback.len());
    }
    assert_eq!(readback, pattern_a);

    // Non-64 KiB, 4 KiB-aligned offset exercises Windows 64 KiB granularity round-down handling.
    let offset_page1 = HOST_PAGE_SIZE as u64;
    let view1 = region
        .map_secondary_view(offset_page1, HOST_PAGE_SIZE)
        .expect("map secondary view at 4 KiB offset");
    let pattern_b: [u8; 16] = *b"PAGE-1-ALIAS-OK!";
    let mut readback_b = [0u8; 16];
    // SAFETY: `offset_page1 + 16 <= region_len` and `view1` covers `[offset_page1..+4096)`.
    unsafe {
        std::ptr::copy_nonoverlapping(pattern_b.as_ptr(), view1.as_ptr(), pattern_b.len());
        std::ptr::copy_nonoverlapping(
            region.as_ptr().add(HOST_PAGE_SIZE),
            readback_b.as_mut_ptr(),
            readback_b.len(),
        );
    }
    assert_eq!(readback_b, pattern_b);

    // Kernel refcounting keeps `view1` valid even after the primary `SharedRegion` drops.
    drop(region);
    let mut after_drop = [0u8; 16];
    // SAFETY: `view1` remains mapped until dropped.
    unsafe {
        std::ptr::copy_nonoverlapping(view1.as_ptr(), after_drop.as_mut_ptr(), after_drop.len());
    }
    assert_eq!(after_drop, pattern_b);
}

#[test]
fn dual_mapped_code_region_wx_aliasing_and_execution() {
    assert!(DualMappedCodeRegion::new(0).is_err());
    assert!(DualMappedCodeRegion::new(123).is_err());

    let mut arena = DualMappedCodeRegion::new(HOST_PAGE_SIZE).expect("create W^X code arena");
    assert_eq!(arena.len(), HOST_PAGE_SIZE);
    assert!(!arena.is_empty());
    assert_ne!(arena.rw_ptr() as usize, arena.rx_ptr() as usize);

    // Verify zero RWX pages on Windows: RW view is PAGE_READWRITE, RX view is PAGE_EXECUTE_READ.
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        use std::mem::{size_of, zeroed};
        use windows_sys::Win32::System::Memory::{
            MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_READWRITE, VirtualQuery,
        };
        // SAFETY: `MEMORY_BASIC_INFORMATION` is a POD struct queried against valid mapped addresses.
        let (rw_prot, rx_prot) = unsafe {
            let mut rw_mbi: MEMORY_BASIC_INFORMATION = zeroed();
            let mut rx_mbi: MEMORY_BASIC_INFORMATION = zeroed();
            assert_ne!(
                VirtualQuery(
                    arena.rw_ptr().cast(),
                    &mut rw_mbi,
                    size_of::<MEMORY_BASIC_INFORMATION>()
                ),
                0
            );
            assert_ne!(
                VirtualQuery(
                    arena.rx_ptr().cast(),
                    &mut rx_mbi,
                    size_of::<MEMORY_BASIC_INFORMATION>()
                ),
                0
            );
            (rw_mbi.Protect, rx_mbi.Protect)
        };
        assert_eq!(rw_prot, PAGE_READWRITE);
        assert_eq!(rx_prot, PAGE_EXECUTE_READ);
    }

    // Write `ret` (`0xC3`) through RW view and verify immediate visibility via RX view.
    let ret_rx = arena.write_code(0, &[0xC3]).expect("write ret opcode");
    // SAFETY: `ret_rx` points to byte 0 of the live RX mapping.
    assert_eq!(unsafe { *ret_rx }, 0xC3);

    // Bounds validation.
    assert!(arena.write_code(HOST_PAGE_SIZE, &[0xC3]).is_err());

    // Emit and execute `mov eax, 42; ret` on x86-64 via the RX alias.
    #[cfg(target_arch = "x86_64")]
    {
        let stub: [u8; 6] = [0xB8, 0x2A, 0x00, 0x00, 0x00, 0xC3];
        let entry = arena.write_code(16, &stub).expect("emit x86_64 stub");
        // SAFETY: `entry` points to valid `mov eax, 42; ret` bytes in a `PAGE_EXECUTE_READ` /
        // `PROT_READ|PROT_EXEC` mapping with no stack or callee-saved register clobbering.
        let func: extern "C" fn() -> u32 = unsafe { std::mem::transmute(entry) };
        assert_eq!(func(), 42);
    }
}

#[test]
fn host_event_cross_thread_signal_and_timeout() {
    let event = Arc::new(HostEvent::new().expect("create HostEvent"));
    match event.notifier_handle() {
        #[cfg(all(windows, target_arch = "x86_64"))]
        NotifierHandle::WindowsEvent(raw) => assert_ne!(raw, 0),
        #[cfg(target_os = "linux")]
        NotifierHandle::LinuxEventFd(fd) => assert!(fd >= 0),
        other => panic!("unexpected NotifierHandle: {other:?}"),
    }

    assert_eq!(event.try_wait().expect("try_wait"), WaitOutcome::TimedOut);
    assert_eq!(
        event
            .wait_timeout(Duration::from_millis(15))
            .expect("short timeout wait"),
        WaitOutcome::TimedOut
    );

    // Cross-thread wake test.
    let signaler_evt = Arc::clone(&event);
    let signaler = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        signaler_evt.signal().expect("signal HostEvent");
    });
    assert_eq!(
        event
            .wait_timeout(Duration::from_secs(2))
            .expect("wait for cross-thread signal"),
        WaitOutcome::Signaled
    );
    signaler.join().expect("join signaler thread");

    // Auto-reset semantics: signal was consumed by the wait above.
    assert_eq!(
        event.try_wait().expect("auto-reset try_wait"),
        WaitOutcome::TimedOut
    );

    // Pre-signaled wait returns immediately.
    event.signal().expect("pre-signal HostEvent");
    assert_eq!(
        event
            .wait_timeout(Duration::from_millis(50))
            .expect("consume pre-signaled event"),
        WaitOutcome::Signaled
    );
}

#[test]
fn process_hints_apply_gracefully_on_host() {
    let report = apply_vmm_process_hints();
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        assert!(
            report.memory_priority_applied,
            "ProcessMemoryPriority=5 should succeed on Windows: {report:?}"
        );
        assert!(
            report.exec_throttling_disabled,
            "execution-speed throttling opt-out should succeed on Windows: {report:?}"
        );
        if !report.timer_throttling_disabled {
            assert!(
                !report.notes.is_empty(),
                "Win10 P009 timer-throttling refusal must be recorded in notes"
            );
        }
    }
    #[cfg(target_os = "linux")]
    {
        assert!(!report.notes.is_empty());
    }
}
