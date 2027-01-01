//! Safety & contract regression tests for Wave 1A Critic findings (B1–B4, N1–N3).

mod common;

use std::io::{Cursor, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::Duration;

use fyrun_core::vmstate::VmStateManager;
use fyrun_memory::{AlignedBacking, GuestMemoryManager};
use fyrun_types::{
    AddressRangeKind, ContractVersion, Gpa, GuestArch, GuestMemory, MemoryLayout, MemoryProt,
    SharedPoolSlice, VMSTATE_MAGIC, VMSTATE_SCHEMA_V1, VmStateCodec, VmStateHeader, VmmError,
};

use common::{MockCodec, TrackedBacking};

fn participants() -> (VmStateManager, [Arc<Participant>; 4]) {
    let header = VmStateHeader {
        magic: VMSTATE_MAGIC,
        schema_version: VMSTATE_SCHEMA_V1,
        contract_version: ContractVersion::V1_2,
        guest_arch: GuestArch::X86_64,
        vcpu_count: 2,
        ram_bytes: MemoryLayout::GIB,
        arm64_pauth_policy: None,
        disk_bindings: None,
    };
    let mut mgr = VmStateManager::new(header).expect("manager");
    let events = Arc::new(Mutex::new(Vec::new()));
    let devices = ["a", "b", "c", "d"].map(|id| {
        Arc::new(Participant {
            device: MockCodec::new("test", id, 1, &[id.as_bytes()[0], b'!']),
            events: Arc::clone(&events),
        })
    });
    for dev in devices.iter().rev() {
        mgr.register(dev.clone()).expect("register");
    }
    (mgr, devices)
}

struct Participant {
    device: MockCodec,
    events: Arc<Mutex<Vec<String>>>,
}

impl VmStateCodec for Participant {
    fn device_kind(&self) -> &'static str {
        self.device.kind
    }

    fn instance_id(&self) -> String {
        self.device.instance_id()
    }

    fn state_version(&self) -> u32 {
        self.device.version
    }

    fn quiesce(&self) -> Result<(), VmmError> {
        let event = format!("q{}", self.device.id);
        self.events.lock().unwrap().push(event);
        self.device.quiesce()
    }

    fn resume(&self) -> Result<(), VmmError> {
        let event = format!("r{}", self.device.id);
        self.events.lock().unwrap().push(event);
        self.device.resume()
    }

    fn save_to(&self, writer: &mut dyn Write) -> Result<(), VmmError> {
        self.device.save_to(writer)
    }

    fn load_from(&self, version: u32, reader: &mut dyn Read) -> Result<(), VmmError> {
        // This decoder expects exactly two bytes. Commit the first before
        // testing for a simulated device failure, then let the mock read both.
        let mut first = [0];
        reader.read_exact(&mut first).expect("first byte");
        self.device.payload.lock().unwrap()[0] = first[0];
        self.device
            .load_from(version, &mut first.as_slice().chain(reader.take(1)))
    }
}

#[test]
fn failed_quiesce_rolls_back_only_the_successful_prefix_once() {
    let (mgr, [a, b, c, _]) = participants();
    let mut snap = Cursor::new(Vec::new());
    mgr.save(&mut snap).expect("save");
    snap.set_position(0);
    a.events.lock().unwrap().clear();
    c.device.fail_quiesce.store(true, Ordering::SeqCst);
    let mut out = Cursor::new(Vec::new());
    assert!(mgr.save(&mut out).is_err());
    assert!(out.into_inner().is_empty());
    assert_eq!(*a.events.lock().unwrap(), ["qa", "qb", "qc", "rb", "ra"]);
    a.events.lock().unwrap().clear();
    assert!(mgr.restore(&mut snap).is_err());
    assert_eq!(*a.events.lock().unwrap(), ["qa", "qb", "qc", "rb", "ra"]);
    assert!(!a.device.quiesced.load(Ordering::SeqCst));
    assert!(!b.device.quiesced.load(Ordering::SeqCst));
}

#[test]
fn failed_save_resumes_once_in_reverse_and_repeated_resume_is_idempotent() {
    let (mgr, [a, ..]) = participants();
    assert!(mgr.save(&mut Cursor::new(&mut [0u8; 1][..])).is_err());
    assert_eq!(
        *a.events.lock().unwrap(),
        ["qa", "qb", "qc", "qd", "rd", "rc", "rb", "ra"]
    );
    assert!(!a.device.quiesced.load(Ordering::SeqCst));
    a.resume().expect("second resume");
    assert!(!a.device.quiesced.load(Ordering::SeqCst));
    assert_eq!(*a.device.payload.lock().unwrap(), b"a!");
}

#[test]
fn b1_truncation_and_trailing_envelope_bytes_fail_before_quiesce() {
    let (mgr, devices) = participants();
    let mut snap = Cursor::new(Vec::new());
    mgr.save(&mut snap).expect("save");
    let mut raw = snap.into_inner();
    devices[0].events.lock().unwrap().clear();
    for dev in &devices {
        *dev.device.payload.lock().unwrap() = b"xy".to_vec();
    }
    let truncated = &raw[..raw.len() - 4];
    assert!(mgr.restore(&mut Cursor::new(truncated)).is_err());
    raw.push(0);
    let err = mgr.restore(&mut Cursor::new(raw)).unwrap_err().to_string();
    assert!(err.contains("trailing bytes after VMState footer"));
    assert!(devices[0].events.lock().unwrap().is_empty());
    for dev in devices {
        assert_eq!(*dev.device.payload.lock().unwrap(), b"xy");
        assert!(!dev.device.quiesced.load(Ordering::SeqCst));
    }
}

#[test]
fn section_trailing_byte_is_rejected_even_when_decoder_returns_success() {
    let (mgr, devices) = participants();
    devices[1].device.payload.lock().unwrap().push(0);
    let mut snap = Cursor::new(Vec::new());
    mgr.save(&mut snap).expect("save");
    snap.set_position(0);
    let err = mgr.restore(&mut snap).unwrap_err().to_string();
    assert!(err.contains("section (test, b) consumed 2 bytes, expected 3"));
    assert!(
        devices
            .iter()
            .all(|dev| dev.device.quiesced.load(Ordering::SeqCst))
    );
}

#[test]
fn b1_partial_write_error_or_unwind_keeps_all_devices_quiesced() {
    for panic in [false, true] {
        let (mgr, devices) = participants();
        let mut snap = Cursor::new(Vec::new());
        mgr.save(&mut snap).expect("save");
        snap.set_position(0);
        for dev in &devices {
            *dev.device.payload.lock().unwrap() = b"xy".to_vec();
        }
        let second = &devices[1].device;
        if panic {
            second.panic_load.store(true, Ordering::SeqCst);
            let unwind =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| mgr.restore(&mut snap)));
            assert!(unwind.is_err());
        } else {
            second.fail_load.store(true, Ordering::SeqCst);
            let err = mgr.restore(&mut snap).unwrap_err();
            assert!(err.to_string().contains("left quiesced"));
        }
        for (dev, expected) in devices.iter().zip([b"a!", b"by", b"xy", b"xy"]) {
            assert_eq!(*dev.device.payload.lock().unwrap(), expected);
            assert!(dev.device.quiesced.load(Ordering::SeqCst));
            assert_eq!(dev.device.resume_calls.load(Ordering::SeqCst), 1);
        }
    }
}

#[test]
fn b2_concurrent_overlapping_read_write_and_atomic_u16_stress() {
    let compact = MemoryLayout {
        low_ram_limit: 64 * 1024,
        pci_mmio32_base: 64 * 1024,
        pci_mmio32_size: 64 * 1024,
        pcie_ecam_base: 128 * 1024,
        pcie_ecam_size: 64 * 1024,
        high_ram_base: 256 * 1024,
    };
    let mem = Arc::new(GuestMemoryManager::new_ram(compact, 64 * 1024).expect("mem"));
    let stop = Arc::new(AtomicBool::new(false));
    let start = Arc::new(Barrier::new(5));

    let mut threads = Vec::new();
    for tid in 0..4u8 {
        let (mem, stop, start) = (Arc::clone(&mem), Arc::clone(&stop), Arc::clone(&start));
        threads.push(std::thread::spawn(move || {
            start.wait();
            let pattern = [tid.wrapping_add(1); 37];
            let mut buf = [0u8; 37];
            while !stop.load(Ordering::Acquire) {
                mem.write_gpa(Gpa(0x103), &pattern).expect("write");
                mem.read_gpa(Gpa(0x100), &mut buf).expect("read");
                mem.store_u16_atomic(Gpa(0x108), u16::from(tid) << 8 | 0x5A)
                    .expect("store u16");
                let _ = mem.load_u16_atomic(Gpa(0x108)).expect("load u16");
            }
        }));
    }
    start.wait();
    std::thread::sleep(Duration::from_millis(60));
    stop.store(true, Ordering::Release);
    for t in threads {
        t.join().expect("thread joined");
    }
}

#[test]
fn b4_n1_n2_n3_layout_enforcement_alignment_retryable_drain_and_pinned_slice() {
    // B4: macos_q35() forbids RAM inside PCI MMIO hole [1 GiB .. 3.5 GiB) and unaligned regions.
    let mgr = GuestMemoryManager::empty(MemoryLayout::macos_q35()).expect("empty");
    let page = Arc::new(AlignedBacking::allocate(4096).expect("page"));

    for (gpa, len, reason) in [
        (0x4000_0000, 4096, "RAM inside macos_q35 PCI MMIO hole"),
        (0x1001, 4096, "unaligned GPA"),
        (0x0000, 512, "unaligned length"),
    ] {
        let result = mgr.map_region_slice(
            Gpa(gpa),
            page.clone(),
            0,
            len,
            AddressRangeKind::Ram,
            MemoryProt::RWX,
            true,
        );
        assert!(result.is_err(), "{reason} must be rejected");
    }
    // SharedPool overlapping ECAM must be rejected.
    assert!(
        mgr.map_region_slice(
            Gpa(0xE000_0000),
            page.clone(),
            0,
            4096,
            AddressRangeKind::SharedPool,
            MemoryProt::RW,
            false,
        )
        .is_err(),
        "SharedPool overlapping ECAM must be rejected"
    );

    // N1 + N2 + N3: PinnedGuestSlice pins the SharedPool region, first short timeout can be
    // retried cleanly, and Duration::MAX wait never panics.
    let drops = Arc::new(AtomicUsize::new(0));
    let pool_backing = Arc::new(TrackedBacking {
        inner: AlignedBacking::allocate(64 * 1024).expect("pool"),
        drops: Arc::clone(&drops),
    });
    let slice = SharedPoolSlice {
        gpa: Gpa(0x000a_c000_0000),
        length: 64 * 1024,
    };
    let id = mgr
        .map_shared_pool_slice(slice, pool_backing, 0, MemoryProt::RW)
        .expect("map shared pool");

    let pinned = mgr.pin_range(slice.gpa, 4096).expect("pin_range");
    pinned.write_atomic(0, b"pinned-ok").expect("write");
    let mut rd = [0u8; 9];
    pinned.read_atomic(0, &mut rd).expect("read");
    assert_eq!(&rd, b"pinned-ok");

    // Timeout while pinned -> error, region stays tracked in retiring map for retry.
    assert!(
        mgr.unmap_region_and_wait(id, Duration::from_millis(15))
            .is_err()
    );
    assert_eq!(drops.load(Ordering::SeqCst), 0);

    // Drop pin -> retry with Duration::MAX (N2: must not panic on Instant + Duration::MAX) succeeds.
    drop(pinned);
    mgr.unmap_region_and_wait(id, Duration::MAX)
        .expect("retry drain after pin drop");
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}
