use crate::common::virtio_queue as queue;
use fyrun_devices::PciSlot::{self, VirtioVsock as SLOT};
use fyrun_host::{
    IpcAddress, IpcStream, WaitOutcome,
    rdbp::{ChannelState, WorkerEndpoint, sha256_hex},
};
use fyrun_hypervisor::MockHypervisorVm;
use fyrun_machine_x86::{
    Boot, Machine, MachineBuilder, PluginSpec, Topology, VsockPort, X86GuestProfile,
};
use fyrun_types::{
    BusAccessResult::Handled, Gpa, RdbpDescriptor, RdbpDeviceKind, RdbpHandshake, VmmError,
    VsockBackend, VsockPacket, rdbp_features,
};
use std::{
    io::{Cursor, Read, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(20);
const CFG: u64 = 0xe000_0000 + (0x12 << 15);
const BUF: u64 = 0x50000;
fn machine() -> Machine {
    let topology = Topology::new(
        X86GuestProfile::LinuxGpu.blueprint(1).unwrap(),
        4 << 20,
        None,
    )
    .unwrap();
    Machine::new(
        topology,
        Arc::new(MockHypervisorVm::default()),
        Boot::Manual,
    )
    .unwrap()
}
fn read(m: &Machine, addr: u64) -> u32 {
    let mut b = [0; 4];
    assert_eq!(m.bus().mmio_read(Gpa(addr), &mut b), Handled);
    u32::from_le_bytes(b)
}
fn base(slot: PciSlot) -> u64 {
    0xc000_0000 + (slot as u64) * 65536
}
fn descriptor(m: &Machine, q: u16, len: u32) {
    let d = queue::desc(SLOT) + u64::from(q) * 0x1000;
    let entry = [BUF as u32, 0, len, if q == 1 { 0 } else { 2 }];
    m.memory()
        .write_gpa(Gpa(d), entry.map(u32::to_le_bytes).as_flattened())
        .unwrap();
}
fn frame(src: u64, dst: u64) -> Vec<u8> {
    let mut b = vec![];
    b.extend(src.to_le_bytes());
    b.extend(dst.to_le_bytes());
    for n in [src as u32, dst as u32, 4, 0x50001, 0, 4096, 0] {
        b.extend(n.to_le_bytes());
    }
    b.extend(b"ping");
    b
}
fn tx(m: &Machine) {
    let bytes = frame(42, 2);
    descriptor(m, 1, bytes.len() as u32);
    m.memory().write_gpa(Gpa(BUF), &bytes).unwrap();
    queue::submit(m, SLOT, 1, &[0]);
}
fn rx(m: &Machine) {
    descriptor(m, 0, 48);
    queue::submit(m, SLOT, 0, &[0]);
    let mut buf = [0; 48];
    m.memory().read_gpa(Gpa(BUF), &mut buf).unwrap();
    assert_eq!(buf.to_vec(), frame(2, 42));
}
#[derive(Default)]
struct Echo(Mutex<Option<VsockPacket>>, AtomicUsize);
impl VsockBackend for Echo {
    fn guest_cid(&self) -> u64 {
        42
    }
    fn send_packet(&self, mut p: VsockPacket) -> Result<(), VmmError> {
        std::mem::swap(&mut p.src, &mut p.dst);
        *self.0.lock().unwrap() = Some(p);
        Ok(())
    }
    fn recv_packet(&self) -> Result<Option<VsockPacket>, VmmError> {
        Ok(self.0.lock().unwrap().take())
    }
    fn reset(&self) -> Result<(), VmmError> {
        self.1.fetch_add(1, Ordering::SeqCst);
        self.0.lock().unwrap().take();
        Ok(())
    }
}
#[test]
fn slot_12_rings_and_transport_reset() {
    let backend = Arc::new(Echo::default());
    let bare = machine();
    assert_eq!(read(&bare, CFG), u32::MAX);
    let mut m = MachineBuilder::new(bare)
        .virtio_vsock(backend.clone())
        .unwrap()
        .build();
    assert_eq!(SLOT as u8, 0x12);
    assert_eq!(read(&m, CFG), 0x1053_1af4);
    assert!(m.attach_virtio_vsock(backend.clone()).is_err());
    queue::setup(&m, SLOT, 0, 3);
    tx(&m);
    rx(&m);
    descriptor(&m, 2, 4);
    let mut snap = Cursor::new(vec![]);
    let sections = m.save(&mut snap).unwrap();
    assert!(sections.iter().any(|s| s.instance_id == "00:12.0-gsi22"));
    let before = backend.1.load(Ordering::SeqCst);
    let mut wrong = machine();
    wrong
        .attach_virtio_vsock(VsockPort::new(43, None).unwrap())
        .unwrap();
    assert!(wrong.restore(&mut Cursor::new(snap.get_ref())).is_err());
    snap.set_position(0);
    m.restore(&mut snap).unwrap();
    assert_eq!(backend.1.load(Ordering::SeqCst), before + 1);
    m.memory().write_gpa(Gpa(BUF), &[0xff; 4]).unwrap();
    queue::submit(&m, SLOT, 2, &[0]);
    let mut event = [1; 4];
    m.memory().read_gpa(Gpa(BUF), &mut event).unwrap();
    assert_eq!(event, [0; 4]);
    let d = queue::desc(SLOT) + 0x2000;
    m.memory().store_u16_atomic(Gpa(d + 0x402), 2).unwrap();
    queue::put(
        &m,
        base(SLOT) + fyrun_devices::virtio::NOTIFY + 8,
        &2u16.to_le_bytes(),
    );
    assert_eq!(m.memory().load_u16_atomic(Gpa(d + 0x802)).unwrap(), 1);
    tx(&m);
    rx(&m);
}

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
fn hello() -> RdbpHandshake {
    RdbpHandshake {
        abi_major: 1,
        abi_minor: 0,
        plugin_id: "test.echo".into(),
        plugin_version: "1".into(),
        kind: RdbpDeviceKind::Vsock,
        features: rdbp_features::PRIVATE_SHM_COPY | rdbp_features::STATELESS_RESET,
        queue_count: 1,
        ring_depth: 16,
        arena_bytes: 2 << 20,
        worker_pid: 0,
    }
}
#[test]
fn worker_child() {
    let Some(name) = std::env::args().find(|a| a.starts_with("q35-worker-")) else {
        return;
    };
    // SAFETY: The parent test supervisor sends unique handles and a mapping matching hello().
    let mut w = unsafe { WorkerEndpoint::connect(&address(&name), hello(), TIMEOUT) }.unwrap();
    loop {
        assert_eq!(w.wait_submission(TIMEOUT).unwrap(), WaitOutcome::Signaled);
        while let Some((d, bytes)) = w.try_request().unwrap() {
            if bytes == b"crash" {
                std::process::exit(17);
            }
            let reply = if bytes == frame(42, 2) {
                frame(2, 42)
            } else {
                bytes
            };
            w.write_payload(&d, &reply).unwrap();
            w.publish(d).unwrap();
            w.signal().unwrap();
        }
    }
}
fn spec(mode: &str) -> PluginSpec {
    let executable = std::env::current_exe().unwrap();
    let name = format!("q35-worker-{}-{mode}", std::process::id());
    PluginSpec {
        artifact_sha256: sha256_hex(&executable).unwrap(),
        executable,
        address: address(&name),
        args: vec![
            "--exact".into(),
            "q35_devices::vsock_rdbp::worker_child".into(),
            "--skip".into(),
            name,
        ],
        hello: hello(),
    }
}
fn until<T>(mut check: impl FnMut() -> Option<T>) -> T {
    let t = Instant::now();
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(t.elapsed() < TIMEOUT);
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[cfg(windows)]
fn observe(pid: u32) -> impl FnOnce() {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
    // SAFETY: Windows SDK processthreadsapi.h and synchapi.h declarations.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, id: u32) -> RawHandle;
        fn WaitForSingleObject(handle: RawHandle, timeout: u32) -> u32;
    }
    // SAFETY: Request SYNCHRONIZE access to the live contained worker.
    let h = unsafe { OpenProcess(0x100000, 0, pid) };
    assert!(!h.is_null());
    // SAFETY: h is a fresh, non-null process handle, now exclusively owned.
    let handle = unsafe { OwnedHandle::from_raw_handle(h) };
    move || {
        // SAFETY: handle is retained through the wait.
        assert_eq!(unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) }, 0);
    }
}
#[cfg(target_os = "linux")]
fn observe(pid: u32) -> impl FnOnce() {
    move || assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists())
}

#[test]
fn pinned_worker_snapshot_crash_and_reap() {
    let mut m = machine();
    let spec = spec("generic");
    let mut bad = spec.clone();
    bad.artifact_sha256 = "0".repeat(64);
    assert!(m.attach_plugin(bad).is_err());
    m.attach_plugin(spec).unwrap();
    let p = m.plugin().unwrap();
    let reaped = observe(p.pid().unwrap());
    let d = p.submit(RdbpDescriptor::default(), b"abc").unwrap();
    assert!(m.save(&mut Cursor::new(vec![])).is_err());
    let p = m.plugin().unwrap();
    assert_eq!(until(|| p.try_complete().unwrap()), (d, b"abc".to_vec()));
    let mut snap = Cursor::new(vec![]);
    let sections = m.save(&mut snap).unwrap();
    assert!(
        sections
            .iter()
            .any(|s| s.device_kind == "plugin" && s.instance_id == "test.echo")
    );
    snap.set_position(0);
    m.restore(&mut snap).unwrap();
    let hash = m.plugin().unwrap().metadata().artifact_sha256.as_bytes();
    let i = snap
        .get_ref()
        .windows(hash.len())
        .position(|b| b == hash)
        .unwrap();
    snap.get_mut()[i] ^= 1;
    snap.set_position(0);
    assert!(m.restore(&mut snap).is_err());
    snap.get_mut()[i] ^= 1;
    snap.set_position(0);
    m.restore(&mut snap).unwrap();
    let p = m.plugin().unwrap();
    let d = p.submit(RdbpDescriptor::default(), b"crash").unwrap();
    until(|| (p.poll().unwrap() == ChannelState::Degraded).then_some(()));
    assert_eq!(p.take_failed().unwrap(), [d.request_id]);
    assert!(p.submit(RdbpDescriptor::default(), b"later").is_err());
    reaped();
    m.resume().unwrap();
    m.pause().unwrap();
    m.save(&mut Cursor::new(vec![])).unwrap();
    m.close().unwrap();
}
#[test]
fn plugin_snapshot_requires_drained_vsock_queues() {
    let mut m = machine();
    m.attach_plugin(spec("snapshot")).unwrap();
    m.attach_plugin_vsock(42).unwrap();
    queue::setup(&m, SLOT, 0, 3);
    let mut snapshot = Cursor::new(Vec::new());

    // Guest TX is retired, but the bridge has not submitted it to the worker yet.
    tx(&m);
    assert!(matches!(m.save(&mut snapshot), Err(VmmError::VmState(_))));
    assert!(snapshot.get_ref().is_empty());

    // Withhold the RX descriptor until the reply has actually left the worker.
    until(|| {
        assert_eq!(m.plugin().unwrap().poll().unwrap(), ChannelState::Ready);
        match m.save(&mut snapshot) {
            Err(VmmError::VmState(s)) if s == "plugin requests outstanding" => None,
            Err(VmmError::VmState(s)) if s == "plugin vsock packets queued" => Some(()),
            other => panic!("expected pending request or undelivered RX, got {other:?}"),
        }
    });
    assert!(snapshot.get_ref().is_empty());
    rx(&m);
    m.save(&mut snapshot).unwrap();
    assert!(!snapshot.get_ref().is_empty());
    m.close().unwrap();
}

#[test]
fn worker_vsock_and_normal_teardown() {
    let mut m = machine();
    m.attach_plugin(spec("vsock")).unwrap();
    let reaped = observe(m.plugin().unwrap().pid().unwrap());
    m.attach_plugin_vsock(42).unwrap();
    queue::setup(&m, SLOT, 0, 3);
    tx(&m);
    descriptor(&m, 0, 48);
    let d = queue::desc(SLOT);
    m.memory().store_u16_atomic(Gpa(d + 0x402), 1).unwrap();
    until(|| {
        assert_eq!(m.plugin().unwrap().poll().unwrap(), ChannelState::Ready);
        queue::put(
            &m,
            base(SLOT) + fyrun_devices::virtio::NOTIFY,
            &0u16.to_le_bytes(),
        );
        (m.memory().load_u16_atomic(Gpa(d + 0x802)).unwrap() == 1).then_some(())
    });
    let mut data = [0; 48];
    m.memory().read_gpa(Gpa(BUF), &mut data).unwrap();
    assert_eq!(data.to_vec(), frame(2, 42));
    m.close().unwrap();
    reaped();
}

#[test]
fn local_socket_split_frame_and_reset() {
    let addr = address(&format!("q35-packet-{}", std::process::id()));
    let port = VsockPort::new(42, Some(&addr)).unwrap();
    let mut stream = IpcStream::connect(&addr, TIMEOUT).unwrap();
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    stream.set_write_timeout(Some(TIMEOUT)).unwrap();
    for chunk in frame(2, 42).chunks(7) {
        stream.write_all(chunk).unwrap();
    }
    let mut packet = until(|| port.recv_packet().unwrap());
    std::mem::swap(&mut packet.src, &mut packet.dst);
    port.send_packet(packet).unwrap();
    let mut b = [0; 48];
    stream.read_exact(&mut b).unwrap();
    assert_eq!(b.to_vec(), frame(42, 2));
    port.reset().unwrap();
    match stream.read(&mut b) {
        Ok(0) => {}
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
            ) => {}
        other => panic!("expected peer close, got {other:?}"),
    }
}
