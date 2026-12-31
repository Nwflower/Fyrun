//! Exercise PCI, split queues, local IPC and an actual contained RDBP child.
use crate::common::*;
use fyrun_arm64::ExitReason;
use fyrun_devices::virtio::{DEVICE, NOTIFY};
use fyrun_host::rdbp::{ChannelState, WorkerEndpoint, sha256_hex};
use fyrun_host::{IpcAddress, IpcListener, WaitOutcome};
use fyrun_machine_arm64::platform::{Arm64MachineBackends, plugin::Plugin, vsock::StreamBridge};
use fyrun_machine_arm64::{Arm64Machine, Arm64SmpRunner, SmpEngineKind};
use fyrun_types::{
    Gpa, GuestMemory, RdbpDescriptor, RdbpDeviceKind, RdbpHandshake, VmmError, VsockAddr,
    VsockBackend, VsockOp as Op, VsockPacket, rdbp_features,
};
use std::io::{Read, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

const CID: u64 = 0x1_0000_0003;
const TIMEOUT: Duration = Duration::from_secs(10);

fn address(name: &str) -> IpcAddress {
    #[cfg(windows)]
    {
        IpcAddress::local(name).unwrap()
    }
    #[cfg(target_os = "linux")]
    {
        let dir = std::path::Path::new("../../.debug/tmp");
        std::fs::create_dir_all(dir).unwrap();
        IpcAddress::UnixSocket(dir.join(name))
    }
}

fn machine(backends: Arm64MachineBackends) -> Arm64Machine {
    Arm64Machine::new_with_backends(Arm64MachineConfig::new(RAM_BASE, 16 << 20), backends).unwrap()
}

fn queue(i: u16) -> u64 {
    DATA_PA + u64::from(i) * 4096
}

fn configure(m: &mut Arm64Machine) {
    let bar = PCI_MMIO_PA;
    assert_eq!(m.read_u32(ecam(0x12, 0, 0)).unwrap(), 0x1053_1af4);
    m.write_u32(ecam(0x12, 0, 16), bar as u32).unwrap();
    m.write_u16(ecam(0x12, 0, 4), 6).unwrap();
    assert_eq!(m.read_u64(bar + DEVICE).unwrap(), CID);
    for status in [1, 3] {
        m.write_u8(bar + 20, status).unwrap();
    }
    m.write_u32(bar + 8, 1).unwrap();
    m.write_u32(bar + 12, 1).unwrap();
    m.write_u8(bar + 20, 11).unwrap();
    for i in 0..3 {
        m.write_u16(bar + 22, i).unwrap();
        m.write_u16(bar + 24, 8).unwrap();
        for (offset, addr) in [
            (32, queue(i)),
            (40, queue(i) + 0x400),
            (48, queue(i) + 0x800),
        ] {
            m.write_u64(bar + offset, addr).unwrap();
        }
        m.write_u16(bar + 28, 1).unwrap();
    }
    m.write_u8(bar + 20, 15).unwrap();
    assert_eq!(m.read_u8(bar + 20).unwrap(), 15);
}

fn post(m: &mut Arm64Machine, i: u16, addr: u64, size: u32) {
    let q = queue(i);
    let n = read_u16(m.memory(), q + 0x402);
    let head = n % 8;
    let desc = q + 16 * u64::from(head);
    m.write_u64(desc, addr).unwrap();
    m.write_u32(desc + 8, size).unwrap();
    m.write_u16(desc + 12, if i == 1 { 0 } else { 2 }).unwrap();
    m.write_u16(q + 0x404 + 2 * u64::from(head), head).unwrap();
    m.write_u16(q + 0x402, n + 1).unwrap();
    m.write_u16(PCI_MMIO_PA + NOTIFY + 4 * u64::from(i), i)
        .unwrap();
}

fn tx(m: &mut Arm64Machine, op: Op, payload: &[u8]) {
    let mut bytes = CID.to_le_bytes().to_vec();
    bytes.extend(2u64.to_le_bytes());
    for word in [
        123,
        456,
        payload.len() as u32,
        1 | ((op as u32) << 16),
        0,
        4096,
        0,
    ] {
        bytes.extend(word.to_le_bytes());
    }
    bytes.extend(payload);
    m.memory().write_gpa(Gpa(SCRATCH_PA), &bytes).unwrap();
    post(m, 1, SCRATCH_PA, bytes.len() as u32);
    assert_eq!(
        read_u16(m.memory(), queue(1) + 0x802),
        read_u16(m.memory(), queue(1) + 0x402)
    );
}

#[test]
fn pci_stream_echo_and_one_transport_reset_after_restore() {
    assert_eq!(
        build_machine(16, 1).read_u32(ecam(0x12, 0, 0)).unwrap(),
        u32::MAX
    );
    let mut m = machine(Arm64MachineBackends {
        vsock: Some(Arc::new(StreamBridge::new(CID, None).unwrap())),
        ..Default::default()
    });
    configure(&mut m);
    tx(&mut m, Op::Request, &[]);
    post(&mut m, 0, RESULT_PA, 128);
    assert_eq!(read_u16(m.memory(), RESULT_PA + 30), Op::Response as u16);
    tx(&mut m, Op::Rw, b"guest");
    post(&mut m, 0, RESULT_PA, 128);
    assert_eq!(read_u16(m.memory(), queue(0) + 0x802), 2);
    assert_eq!(read_u64(m.memory(), RESULT_PA), 2);
    assert_eq!(read_u64(m.memory(), RESULT_PA + 8), CID);
    assert_eq!(read_u32(m.memory(), RESULT_PA + 40), 5);
    assert_eq!(read_bytes(m.memory(), RESULT_PA + 44, 5), b"guest");
    m.write_u64(RESULT_PA, u64::MAX).unwrap();
    post(&mut m, 2, RESULT_PA, 4);
    post(&mut m, 2, RESULT_PA + 4, 4);
    assert_eq!(read_u16(m.memory(), queue(2) + 0x802), 0);
    let other = machine(Arm64MachineBackends {
        vsock: Some(Arc::new(StreamBridge::new(CID + 1, None).unwrap())),
        ..Default::default()
    });
    let wrong = other
        .save_smp_vmstate(&[other.initial_cpu_state()])
        .unwrap();
    assert!(m.restore_smp_vmstate(&wrong).is_err());
    m.devices().virtio_vsock.as_ref().unwrap().poll().unwrap();
    assert_eq!(read_u16(m.memory(), queue(2) + 0x802), 0);
    tx(&mut m, Op::CreditRequest, &[]);
    post(&mut m, 0, RESULT_PA + 64, 128);
    assert_eq!(
        read_u16(m.memory(), RESULT_PA + 64 + 30),
        Op::CreditUpdate as u16
    );
    let bytes = m.save_smp_vmstate(&[m.initial_cpu_state()]).unwrap();
    let cpus = m.restore_smp_vmstate(&bytes).unwrap();
    write_words(m.memory(), ENTRY_PA, &[0xd503201f]);
    Arm64SmpRunner::new(&m, SmpEngineKind::Interpreter)
        .run_restored(&cpus, 1)
        .unwrap();
    m.devices().virtio_vsock.as_ref().unwrap().poll().unwrap();
    assert_eq!(read_u16(m.memory(), queue(2) + 0x802), 1);
    assert_eq!(read_u64(m.memory(), RESULT_PA), 0xffff_ffff_0000_0000);
    tx(&mut m, Op::Rw, b"stale");
    post(&mut m, 0, RESULT_PA, 128);
    assert_eq!(read_u16(m.memory(), RESULT_PA + 30), Op::Rst as u16);
    tx(&mut m, Op::Request, &[]);
    post(&mut m, 0, RESULT_PA, 128);
    assert_eq!(read_u16(m.memory(), RESULT_PA + 30), Op::Response as u16);
}

fn assert_pending(result: Result<Vec<u8>, VmmError>) {
    assert!(
        matches!(result, Err(VmmError::VmState(msg)) if msg.contains("vsock stream has pending work"))
    );
}

#[test]
fn snapshot_rejects_queued_guest_tx_and_resets_then_recovers() {
    assert!(StreamBridge::new(u64::MAX, None).is_err());
    let mut m = machine(Arm64MachineBackends {
        vsock: Some(Arc::new(StreamBridge::new(CID, None).unwrap())),
        ..Default::default()
    });
    configure(&mut m);
    let cpu = m.initial_cpu_state();
    tx(&mut m, Op::Request, &[]);
    post(&mut m, 0, RESULT_PA, 128);
    tx(&mut m, Op::Rw, b"queued");
    // No RX descriptors. Echo must retain the original guest TX until drain.
    assert_pending(m.save_vmstate(&cpu));
    tx(&mut m, Op::Rw, b" bytes");
    post(&mut m, 0, RESULT_PA, 128);
    assert_eq!(read_bytes(m.memory(), RESULT_PA + 44, 12), b"queued bytes");
    m.save_vmstate(&cpu).unwrap();
    tx(&mut m, Op::Rst, &[]);
    tx(&mut m, Op::Rw, b"stale");
    assert_pending(m.save_vmstate(&cpu));
    post(&mut m, 0, RESULT_PA, 128);
    assert_eq!(read_u16(m.memory(), RESULT_PA + 30), Op::Rst as u16);
    m.save_vmstate(&cpu).unwrap();
}

fn packet(op: Op) -> VsockPacket {
    VsockPacket {
        src: VsockAddr {
            cid: CID,
            port: 123,
        },
        dst: VsockAddr { cid: 2, port: 456 },
        flags: 0,
        op,
        buf_alloc: 2,
        fwd_cnt: 0,
        payload: vec![],
    }
}

fn receive(bridge: &StreamBridge, op: Op) -> VsockPacket {
    let start = Instant::now();
    loop {
        assert!(start.elapsed() < TIMEOUT);
        if let Some(p) = bridge.recv_packet().unwrap() {
            if p.op == Op::CreditUpdate && op != p.op {
                continue;
            }
            assert_eq!(p.op, op);
            return p;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn smp_snapshot_rejects_unconsumed_host_rx_and_resumes_pump() {
    let addr = address(&format!("vsock-save-{}", std::process::id()));
    let listener = IpcListener::bind(&addr).unwrap();
    let bridge = Arc::new(StreamBridge::new(CID, Some(addr)).unwrap());
    let m = machine(Arm64MachineBackends {
        vsock: Some(bridge.clone()),
        ..Default::default()
    });
    let cpus = [m.initial_cpu_state()];
    bridge
        .send_packet(VsockPacket {
            buf_alloc: 0,
            ..packet(Op::Request)
        })
        .unwrap();
    let mut peer = listener.accept_timeout(TIMEOUT).unwrap().unwrap();
    peer.set_write_timeout(Some(TIMEOUT)).unwrap();
    receive(&bridge, Op::Response);
    peer.write_all(b"a").unwrap();
    // CREDIT_REQUEST proves the pump already buffered the byte with no guest credit.
    receive(&bridge, Op::CreditRequest);
    assert_pending(m.save_smp_vmstate(&cpus));
    bridge.send_packet(packet(Op::CreditUpdate)).unwrap();
    assert_eq!(receive(&bridge, Op::Rw).payload, b"a");
    peer.write_all(b"b").unwrap();
    assert_eq!(receive(&bridge, Op::Rw).payload, b"b");
    m.save_smp_vmstate(&cpus).unwrap();
    peer.write_all(b"c").unwrap();
    receive(&bridge, Op::CreditRequest);
    bridge
        .send_packet(VsockPacket {
            fwd_cnt: 2,
            ..packet(Op::CreditUpdate)
        })
        .unwrap();
    assert_eq!(receive(&bridge, Op::Rw).payload, b"c");
    m.save_smp_vmstate(&cpus).unwrap();
}

#[test]
fn local_stream_framing_credit_and_disconnect() {
    let addr = address(&format!("vsock-{}", std::process::id()));
    let listener = IpcListener::bind(&addr).unwrap();
    let b = StreamBridge::new(CID, Some(addr)).unwrap();
    b.send_packet(packet(Op::Request)).unwrap();
    let mut peer = listener.accept_timeout(TIMEOUT).unwrap().unwrap();
    peer.set_read_timeout(Some(TIMEOUT)).unwrap();
    peer.set_write_timeout(Some(TIMEOUT)).unwrap();
    let mut header = [0; 16];
    peer.read_exact(&mut header).unwrap();
    assert_eq!(&header[..8], &CID.to_le_bytes());
    assert_eq!(&header[8..12], &123u32.to_le_bytes());
    assert_eq!(&header[12..], &456u32.to_le_bytes());
    receive(&b, Op::Response);
    b.send_packet(VsockPacket {
        payload: b"ping".to_vec(),
        ..packet(Op::Rw)
    })
    .unwrap();
    let mut request = [0; 4];
    peer.read_exact(&mut request).unwrap();
    assert_eq!(&request, b"ping");
    peer.write_all(b"pong").unwrap();
    assert_eq!(receive(&b, Op::Rw).payload, b"po");
    receive(&b, Op::CreditRequest);
    assert!(b.recv_packet().unwrap().is_none());
    b.send_packet(VsockPacket {
        fwd_cnt: 2,
        ..packet(Op::CreditUpdate)
    })
    .unwrap();
    assert_eq!(receive(&b, Op::Rw).payload, b"ng");
    b.send_packet(VsockPacket {
        fwd_cnt: 4,
        ..packet(Op::CreditRequest)
    })
    .unwrap();
    assert_eq!(receive(&b, Op::CreditUpdate).fwd_cnt, 4);
    b.send_packet(VsockPacket {
        flags: 3,
        ..packet(Op::Shutdown)
    })
    .unwrap();
    receive(&b, Op::Rst);
    drop(b);
    match peer.read(&mut request) {
        Ok(0) => {}
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
            ) => {}
        result => panic!("expected closed stream: {result:?}"),
    }
}

fn hello() -> RdbpHandshake {
    RdbpHandshake {
        abi_major: 1,
        abi_minor: 0,
        kind: RdbpDeviceKind::Vsock,
        plugin_id: "test.echo".into(),
        plugin_version: "1".into(),
        features: rdbp_features::PRIVATE_SHM_COPY | rdbp_features::STATELESS_RESET,
        queue_count: 1,
        ring_depth: 16,
        arena_bytes: 4096,
        worker_pid: 0,
    }
}

#[test]
fn worker_child() {
    let Some(name) = std::env::args().find(|s| s.starts_with("arm64-rdbp-")) else {
        return;
    };
    // SAFETY: Our test supervisor supplies a fixed mapping and two fresh, owned events.
    let mut peer = unsafe { WorkerEndpoint::connect(&address(&name), hello(), TIMEOUT) }.unwrap();
    assert_eq!(
        peer.wait_submission(TIMEOUT).unwrap(),
        WaitOutcome::Signaled
    );
    let (desc, data) = peer.try_request().unwrap().unwrap();
    assert_eq!(data, b"ping");
    peer.write_payload(&desc, b"pong").unwrap();
    peer.publish(desc).unwrap();
    peer.signal().unwrap();
    // No request is outstanding while the parent saves and restores RAM.
    // Bound that interval separately from the guest's request timeout.
    assert_eq!(
        peer.wait_submission(Duration::from_secs(180)).unwrap(),
        WaitOutcome::Signaled
    );
    let (_, data) = peer.try_request().unwrap().unwrap();
    assert_eq!(data, b"stop");
    std::process::exit(17);
}

#[cfg(windows)]
fn assert_reaped(pid: u32) {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> isize;
        fn WaitForSingleObject(handle: isize, timeout: u32) -> u32;
        fn CloseHandle(handle: isize) -> i32;
    }
    // SAFETY: Worker still holds the process object. Open a wait-only handle and close it once.
    unsafe {
        let h = OpenProcess(0x0010_0000, 0, pid);
        assert_ne!(h, 0);
        let status = WaitForSingleObject(h, 0);
        assert_ne!(CloseHandle(h), 0);
        assert_eq!(status, 0);
    }
}
#[cfg(target_os = "linux")]
fn assert_reaped(pid: u32) {
    assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
}

#[test]
fn attached_worker_roundtrip_snapshot_and_crash() {
    let path = std::env::current_exe().unwrap();
    let name = format!("arm64-rdbp-{}", std::process::id());
    let hash = sha256_hex(&path).unwrap();
    let args = [
        "--exact".into(),
        "devices::vsock::worker_child".into(),
        "--skip".into(),
        name.clone(),
    ];
    let worker = Plugin::launch(&path, &hash, &args, &address(&name), hello()).unwrap();
    let m = machine(Arm64MachineBackends {
        plugin: Some(worker),
        ..Default::default()
    });
    let plugin = m.devices().plugin.as_ref().unwrap();
    let pid = plugin.pid().unwrap();
    let d = plugin.submit(RdbpDescriptor::default(), b"ping").unwrap();
    let start = Instant::now();
    loop {
        if let Some(packet) = plugin.try_complete().unwrap() {
            assert_eq!(packet, (d, b"pong".to_vec()));
            break;
        }
        assert!(start.elapsed() < TIMEOUT);
        std::thread::sleep(Duration::from_millis(2));
    }
    let bytes = m.save_vmstate(&m.initial_cpu_state()).unwrap();
    for key in ["plugin:test.echo", &hash] {
        assert!(bytes.windows(key.len()).any(|w| w == key.as_bytes()));
    }
    m.restore_vmstate(&bytes).unwrap();
    // Trigger the failure from an actual guest PL011 write, then execute SYSTEM_OFF.
    assert_eq!(plugin.state().unwrap(), ChannelState::Ready);
    let channel = plugin.clone();
    m.uart()
        .set_tx_sink(Some(Arc::new(move |_| {
            let lost = channel.submit(RdbpDescriptor::default(), b"stop")?;
            let deadline = Instant::now() + TIMEOUT;
            while channel.state()? == ChannelState::Ready {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(channel.take_failed()?, [lost.request_id]);
            assert!(channel.submit(RdbpDescriptor::default(), b"stop").is_err());
            Ok(())
        })))
        .unwrap();
    let mut asm = Asm::new();
    asm.mov_imm(1, UART_DR);
    asm.mov_imm(2, 33);
    asm.str32(2, 1, 0);
    hvc_system_off(&mut asm);
    write_words(m.memory(), ENTRY_PA, &asm.finish());
    let out = Arm64SmpRunner::new(&m, SmpEngineKind::Interpreter)
        .run(m.initial_cpu_state(), 32)
        .unwrap();
    assert_eq!(out.vcpus[0].reason, ExitReason::SystemOff);
    assert_eq!(plugin.state().unwrap(), ChannelState::Degraded);
    assert_reaped(pid);
}
