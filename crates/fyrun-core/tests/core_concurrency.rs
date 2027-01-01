//! Integration & multi-threaded concurrency tests for `fyrun-core` (`core-engine-v1`).

mod common;

use std::io::Cursor;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};

use fyrun_core::bus::{BusEdit, DeviceBus};
use fyrun_core::vmstate::{VmStateManager, inspect_header};
use fyrun_types::{
    BusAccessResult, ContractVersion, Gpa, GuestArch, MemoryLayout, PauthPolicy, VMSTATE_MAGIC,
    VMSTATE_SCHEMA_V1, VmStateHeader,
};

use common::{MockCodec, PatternIo, PatternMmio};

#[test]
fn bus_8_thread_concurrent_mmio_pio_and_live_bar_remap_stress() {
    let bus = Arc::new(DeviceBus::new());
    let static_dev = Arc::new(PatternMmio::new(0x1111));
    let bar_dev = Arc::new(PatternMmio::new(0x2222));
    let io_dev = Arc::new(PatternIo {
        tag: 0x3300,
        writes: AtomicU64::new(0),
    });

    bus.register_mmio(Gpa(0x4000_0000), 0x1000, static_dev.clone())
        .expect("static");
    let bar_id = bus
        .register_mmio(Gpa(0x5000_0000), 0x1000, bar_dev.clone())
        .expect("bar");
    let io_id = bus.register_io(0x1000, 0x20, io_dev.clone()).expect("io");
    assert_eq!(bus.generation().expect("gen"), 3);

    // Boundary straddle & overlap checks on single thread first.
    let mut b4 = [0u8; 4];
    assert_eq!(
        bus.mmio_read(Gpa(0x4000_0FFE), &mut b4),
        BusAccessResult::Fault
    );
    assert_eq!(
        bus.mmio_read(Gpa(0x3FFF_FFFE), &mut b4),
        BusAccessResult::Fault
    );
    assert_eq!(
        bus.mmio_read(Gpa(0x2000_0000), &mut b4),
        BusAccessResult::Unmapped
    );

    let done = Arc::new(AtomicBool::new(false));
    let start = Arc::new(Barrier::new(9));
    let total_reads = Arc::new(AtomicU64::new(0));

    let mut handles = Vec::new();
    for tid in 0..8u32 {
        let (bus, done, start, total_reads) = (
            Arc::clone(&bus),
            Arc::clone(&done),
            Arc::clone(&start),
            Arc::clone(&total_reads),
        );
        handles.push(std::thread::spawn(move || {
            start.wait();
            let mut last_gen = 0u64;
            let mut local_ops = 0u64;
            while !done.load(Ordering::Acquire) {
                let snap = bus.snapshot().expect("snapshot");
                let gen_now = snap.generation();
                assert!(gen_now >= last_gen, "generation regressed on thread {tid}");
                last_gen = gen_now;

                let mut buf = [0u8; 4];
                assert_eq!(
                    snap.mmio_read(Gpa(0x4000_0010), &mut buf),
                    BusAccessResult::Handled
                );
                assert_eq!(u32::from_le_bytes(buf), (0x1111u32 << 16) | 0x10);

                for base in [0x5000_0000u64, 0x6000_0000u64] {
                    let mut b = [0u8; 4];
                    match snap.mmio_read(Gpa(base + 0x20), &mut b) {
                        BusAccessResult::Handled => {
                            assert_eq!(u32::from_le_bytes(b), (0x2222u32 << 16) | 0x20);
                        }
                        BusAccessResult::Unmapped => {}
                        BusAccessResult::Fault => panic!("unexpected MMIO fault during BAR remap"),
                    }
                }
                let _ = snap.mmio_write(Gpa(0x4000_0004), &[1, 2, 3, 4]);

                for port in [0x1004u16, 0x2004u16] {
                    let mut ib = [0u8; 2];
                    match snap.io_read(port, &mut ib) {
                        BusAccessResult::Handled => assert_eq!(u16::from_le_bytes(ib), 0x3304),
                        BusAccessResult::Unmapped => {}
                        BusAccessResult::Fault => panic!("unexpected PIO fault during remap"),
                    }
                }
                local_ops += 1;
            }
            total_reads.fetch_add(local_ops, Ordering::Relaxed);
        }));
    }

    start.wait();
    let remap_rounds = 200u64;
    for round in 0..remap_rounds {
        let next_mmio = if round % 2 == 0 {
            Gpa(0x6000_0000)
        } else {
            Gpa(0x5000_0000)
        };
        let next_io = if round % 2 == 0 { 0x2000 } else { 0x1000 };
        let g = bus
            .apply_batch(&[
                BusEdit::RemapMmio {
                    id: bar_id,
                    new_base: next_mmio,
                    new_size: 0x1000,
                },
                BusEdit::RemapIo {
                    id: io_id,
                    new_base: next_io,
                    new_size: 0x20,
                },
            ])
            .expect("atomic batch remap");
        assert_eq!(g, 3 + round + 1);
        assert!(bus.remap_mmio(bar_id, Gpa(0x4000_0800), 0x1000).is_err());
        assert_eq!(bus.generation().expect("gen"), g);
    }
    done.store(true, Ordering::Release);

    for h in handles {
        h.join().expect("reader thread joined");
    }
    assert_eq!(bus.generation().expect("final gen"), 3 + remap_rounds);
    assert!(total_reads.load(Ordering::Relaxed) > 0);
    assert!(static_dev.writes.load(Ordering::Relaxed) > 0);
}

#[test]
fn vmstate_roundtrip_dual_devices_refusal_rollback_and_arm64_pauth_mismatch() {
    let header_x86 = VmStateHeader {
        magic: VMSTATE_MAGIC,
        schema_version: VMSTATE_SCHEMA_V1,
        contract_version: ContractVersion::V1_2,
        guest_arch: GuestArch::X86_64,
        vcpu_count: 4,
        ram_bytes: 4 * MemoryLayout::GIB,
        arm64_pauth_policy: None,
        disk_bindings: None,
    };

    let snd0 = Arc::new(MockCodec::new(
        "virtio-sound",
        "virtio-sound-0",
        2,
        b"pcm-0",
    ));
    let snd1 = Arc::new(MockCodec::new(
        "virtio-sound",
        "virtio-sound-1",
        3,
        b"pcm-1-hi",
    ));
    let blk0 = Arc::new(MockCodec::new(
        "virtio-blk",
        "virtio-blk-0",
        1,
        b"blk-state",
    ));

    let mut mgr = VmStateManager::new(header_x86.clone()).expect("mgr");
    mgr.register(snd1.clone()).expect("reg snd1");
    mgr.register(snd0.clone()).expect("reg snd0");
    mgr.register(blk0.clone()).expect("reg blk0");
    assert!(mgr.register(snd0.clone()).is_err());

    let mut stream = Cursor::new(Vec::new());
    let sections = mgr.save(&mut stream).expect("save");
    assert_eq!(sections[0].instance_id, "virtio-blk-0");
    assert_eq!(sections[1].instance_id, "virtio-sound-0");
    assert_eq!(sections[2].instance_id, "virtio-sound-1");
    assert!(!snd0.quiesced.load(Ordering::SeqCst));
    assert!(!snd1.quiesced.load(Ordering::SeqCst));

    *snd0.payload.lock().expect("lock") = b"mut0".to_vec();
    *snd1.payload.lock().expect("lock") = b"mut1".to_vec();
    *blk0.payload.lock().expect("lock") = b"mutb".to_vec();

    let mut r1 = Cursor::new(stream.get_ref().as_slice());
    assert_eq!(inspect_header(&mut r1).expect("inspect"), header_x86);

    let mut r2 = Cursor::new(stream.get_ref().as_slice());
    mgr.restore(&mut r2).expect("restore");
    assert_eq!(*snd0.payload.lock().expect("lock"), b"pcm-0");
    assert_eq!(*snd1.payload.lock().expect("lock"), b"pcm-1-hi");
    assert_eq!(*blk0.payload.lock().expect("lock"), b"blk-state");
    assert_eq!(snd0.restored_version.load(Ordering::SeqCst), 2);
    assert_eq!(snd1.restored_version.load(Ordering::SeqCst), 3);

    // Refusal in check_save_ready leaves all devices running (zero quiesce calls).
    let q_before = blk0.quiesce_calls.load(Ordering::SeqCst);
    snd1.refuse_save.store(true, Ordering::SeqCst);
    assert!(mgr.save(&mut Cursor::new(Vec::new())).is_err());
    assert_eq!(blk0.quiesce_calls.load(Ordering::SeqCst), q_before);
    assert!(!blk0.quiesced.load(Ordering::SeqCst));
    snd1.refuse_save.store(false, Ordering::SeqCst);

    // Mid-quiesce failure rolls back and resumes previously quiesced devices.
    snd1.fail_quiesce.store(true, Ordering::SeqCst);
    assert!(mgr.save(&mut Cursor::new(Vec::new())).is_err());
    assert!(!blk0.quiesced.load(Ordering::SeqCst));
    assert!(!snd0.quiesced.load(Ordering::SeqCst));
    assert_eq!(
        blk0.quiesce_calls.load(Ordering::SeqCst),
        blk0.resume_calls.load(Ordering::SeqCst)
    );
    snd1.fail_quiesce.store(false, Ordering::SeqCst);

    // Truncated stream rejection leaves devices resumed.
    let raw = stream.into_inner();
    assert!(
        mgr.restore(&mut Cursor::new(&raw[..raw.len() - 4]))
            .is_err()
    );
    assert!(!blk0.quiesced.load(Ordering::SeqCst));

    // ARM64 PAuth policy mismatch rejection.
    let arm_null = VmStateHeader {
        magic: VMSTATE_MAGIC,
        schema_version: VMSTATE_SCHEMA_V1,
        contract_version: ContractVersion::V1_2,
        guest_arch: GuestArch::Arm64,
        vcpu_count: 8,
        ram_bytes: 8 * MemoryLayout::GIB,
        arm64_pauth_policy: Some(PauthPolicy::NullCompat),
        disk_bindings: None,
    };
    let arm_qarma5 = VmStateHeader {
        arm64_pauth_policy: Some(PauthPolicy::FullQarma5),
        ..arm_null.clone()
    };
    let mut arm_src = VmStateManager::new(arm_null).expect("arm src");
    arm_src.register(blk0.clone()).expect("reg");
    let mut arm_snap = Cursor::new(Vec::new());
    arm_src.save(&mut arm_snap).expect("arm save");

    let mut arm_dst = VmStateManager::new(arm_qarma5).expect("arm dst");
    arm_dst.register(blk0.clone()).expect("reg");
    let err = arm_dst
        .restore(&mut Cursor::new(arm_snap.into_inner()))
        .expect_err("must reject ARM64 PAuth mismatch");
    assert!(err.to_string().contains("PAuth"));
    assert!(!blk0.quiesced.load(Ordering::SeqCst));
}
