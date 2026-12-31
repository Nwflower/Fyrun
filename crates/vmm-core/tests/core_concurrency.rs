//! Integration & multi-threaded concurrency tests for `vmm-core` (`core-engine-v1`).

mod common;

use std::io::Cursor;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::Duration;

use serde_json::Value;
use vmm_contracts::{
    BusAccessResult, ContractVersion, Gpa, GuestArch, GuestMemory, MemoryLayout, MemoryProt,
    PauthPolicy, SharedPoolSlice, VMSTATE_MAGIC, VMSTATE_SCHEMA_V1, VmStateHeader,
};
use vmm_core::bus::{BusEdit, DeviceBus};
use vmm_core::control::{
    ControlEndpointSpec, ControlHandler, LineAccumulator, MAX_LINE_BYTES, format_ready_event,
    format_stopped_event, handle_request_line,
};
use vmm_core::memory::{AlignedBacking, GuestMemoryManager, RamGpaTranslator};
use vmm_core::vmstate::{VmStateManager, inspect_header};

use common::{MockCodec, MockControl, PatternIo, PatternMmio, TrackedBacking};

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
    let drop_count = Arc::new(AtomicUsize::new(0));
    let pool_backing = Arc::new(TrackedBacking {
        inner: AlignedBacking::allocate(128 * 1024).expect("pool alloc"),
        drops: Arc::clone(&drop_count),
    });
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
    assert_eq!(drop_count.load(Ordering::SeqCst), 0);
    assert!(mem.acquire_lease(pool_slice.gpa, 4096).is_err());

    drop(lease1);
    std::thread::sleep(Duration::from_millis(20));
    assert!(!unmap_done.load(Ordering::SeqCst));
    assert_eq!(drop_count.load(Ordering::SeqCst), 0);

    drop(lease2);
    unmapper.join().expect("unmapper joined");
    assert!(unmap_done.load(Ordering::SeqCst));
    assert_eq!(drop_count.load(Ordering::SeqCst), 1);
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

#[test]
fn control_rpc_v1_roundtrip_aliases_framing_and_error_codes() {
    let h = MockControl::new();
    let rpc = |line: &str| -> Value {
        serde_json::from_str(&handle_request_line(line, &h)).expect("valid json response")
    };

    assert_eq!(
        ControlEndpointSpec::parse("stdio").expect("stdio"),
        ControlEndpointSpec::Stdio
    );
    assert_eq!(
        ControlEndpointSpec::parse(r"pipe:\\.\pipe\reims-1").expect("pipe"),
        ControlEndpointSpec::NamedPipe(r"\\.\pipe\reims-1".into())
    );
    assert_eq!(
        ControlEndpointSpec::parse("unix:/tmp/reims.sock").expect("unix"),
        ControlEndpointSpec::UnixSocket("/tmp/reims.sock".into())
    );
    assert!(ControlEndpointSpec::parse("tcp:127.0.0.1:9000").is_err());

    assert_eq!(rpc(r#"{"id":1,"method":"ping"}"#)["result"]["pong"], true);
    assert_eq!(
        rpc(r#"{"id":2,"method":"hello","extra_ok":1}"#)["result"]["protocol"],
        1
    );
    assert_eq!(rpc(r#"{"id":3,"method":"info"}"#)["result"]["cpus"], 8);
    assert_eq!(
        rpc(r#"{"id":4,"method":"port_forwards"}"#)["result"]["forwards"][0]["guest"],
        22
    );
    assert_eq!(
        rpc(r#"{"id":5,"method":"serial_write","params":{"data":"ls\n"}}"#)["result"]["bytes"],
        3
    );
    assert_eq!(*h.serial.lock().expect("lock"), b"ls\n");
    assert_eq!(
        rpc(r#"{"id":6,"method":"power_button"}"#)["result"]["mode"],
        "acpi"
    );
    assert_eq!(
        rpc(r#"{"id":7,"method":"shutdown","params":{"mode":"force"}}"#)["result"]["mode"],
        "force"
    );
    assert_eq!(rpc(r#"{"id":8,"method":"reboot"}"#)["result"]["ok"], true);
    assert_eq!(
        rpc(r#"{"id":9,"method":"vm_pause"}"#)["result"]["state"],
        "paused"
    );
    assert_eq!(
        rpc(r#"{"id":10,"method":"status"}"#)["result"]["state"],
        "paused"
    );
    assert_eq!(
        rpc(r#"{"id":11,"method":"vm_resume"}"#)["result"]["state"],
        "running"
    );
    assert_eq!(
        rpc(r#"{"id":12,"method":"vm_snapshot_save","params":{"path":"snap.rvms"}}"#)["result"]["bytes"],
        4096
    );
    assert_eq!(
        rpc(r#"{"id":13,"method":"display.info"}"#)["result"]["width"],
        1920
    );

    assert_eq!(
        rpc(r#"{"id":14,"method":"no_such_method"}"#)["error"]["code"],
        "E_UNKNOWN_METHOD"
    );
    assert_eq!(rpc("{not-json")["error"]["code"], "E_INVALID_JSON");
    assert_eq!(
        rpc(r#"{"id":15,"method":"serial.write","params":{"data":"x","bogus":1}}"#)["error"]["code"],
        "E_INVALID_PARAMS"
    );
    assert_eq!(
        rpc(&"x".repeat(MAX_LINE_BYTES + 1))["error"]["code"],
        "E_LINE_TOO_LONG"
    );

    let ready: Value = serde_json::from_str(&format_ready_event(42, &h.forwards())).expect("ready");
    assert_eq!(ready["event"], "ready");
    let stopped: Value = serde_json::from_str(&format_stopped_event("acpi")).expect("stopped");
    assert_eq!(stopped["state"], "stopped");

    let mut acc = LineAccumulator::new();
    let mut seen = Vec::new();
    acc.push(b"{\"id\":1,\"method\":", |r| {
        seen.push(r.map(str::to_owned))
    });
    acc.push(b"\"ping\"}\r\n", |r| seen.push(r.map(str::to_owned)));
    assert_eq!(seen, vec![Ok(r#"{"id":1,"method":"ping"}"#.to_owned())]);
}
