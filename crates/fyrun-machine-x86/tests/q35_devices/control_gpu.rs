pub(super) use crate::common::recorder::Recorder;
use fyrun_control::protocol::{ControlHandler, MAX_LINE_BYTES, PortForwardInfo};
use fyrun_host::{IpcAddress, IpcStream};
use fyrun_hypervisor::{MockHypervisorVm, VcpuCanceller};
use fyrun_machine_x86::{
    Boot, ControlServer, Machine, MachineControlHandle, Topology, X86GuestProfile,
};
use fyrun_types::*;
use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(5);
pub(super) fn machine(hv: Arc<Recorder>) -> Machine {
    let t = Topology::new(
        X86GuestProfile::LinuxGpu.blueprint(2).unwrap(),
        4 << 20,
        None,
    )
    .unwrap();
    Machine::new(t, hv, Boot::Manual).unwrap()
}
fn endpoint(m: Machine) -> (IpcAddress, Arc<MachineControlHandle>, ControlServer) {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let name = format!(
        "q35-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    #[cfg(windows)]
    let addr = IpcAddress::local(&name).unwrap();
    #[cfg(target_os = "linux")]
    let addr = {
        fs::create_dir_all("../../.debug/tmp").unwrap();
        IpcAddress::UnixSocket(PathBuf::from("../../.debug/tmp").join(name))
    };
    let handler =
        Arc::new(MachineControlHandle::new(m).with_forwards(vec![PortForwardInfo::tcp(2222, 22)]));
    let server = ControlServer::start(addr.clone(), handler.clone()).unwrap();
    (addr, handler, server)
}
struct Client(BufReader<IpcStream>);
impl Client {
    fn connect(addr: &IpcAddress) -> Self {
        let stream = IpcStream::connect(addr, TIMEOUT).unwrap();
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        stream.set_write_timeout(Some(TIMEOUT)).unwrap();
        let mut client = Self(BufReader::new(stream));
        let ready = client.line();
        assert!(
            ready.contains(r#""event":"ready""#)
                && ready.contains(r#""protocol":1"#)
                && ready.contains("127.0.0.1:2222")
        );
        client
    }
    fn line(&mut self) -> String {
        let mut s = String::new();
        assert!(self.0.read_line(&mut s).unwrap() > 0);
        s
    }
    fn rpc(&mut self, method: &str, params: &str, expected: &str) -> String {
        writeln!(
            self.0.get_mut(),
            r#"{{"id":7,"method":"{method}","params":{params}}}"#
        )
        .unwrap();
        let line = self.line();
        assert!(
            line.contains(r#""id":7"#) && line.contains(expected),
            "{line}"
        );
        line
    }
    fn ok(&mut self, method: &str, params: &str) {
        self.rpc(method, params, r#""ok":true"#);
    }
}
fn input(m: &Machine, p: u16) -> u8 {
    let mut b = [0];
    assert_eq!(m.bus().io_read(p, &mut b), BusAccessResult::Handled);
    b[0]
}
#[test]
fn real_ipc_serial_sci_hid_and_shutdown() {
    let mut m = machine(Arc::default());
    m.attach_xhci().unwrap();
    assert_eq!(m.bus().io_write(0x602, &[0, 1]), BusAccessResult::Handled);
    let (addr, h, server) = endpoint(m);
    let mut c = Client::connect(&addr);
    c.ok("ping", "null");
    let info = c.rpc("info", "null", r#""arch":"X86_64""#);
    assert!(info.contains(&format!(r#""pid":{}"#, fyrun_host::current_host_pid())));
    let status = c.rpc("status", "null", r#""state":"paused""#);
    for part in [
        r#""cpus":2"#,
        r#""memory_mib":4"#,
        r#""vm_exits":0"#,
        r#""elapsed_ms":"#,
        "127.0.0.1:2222",
    ] {
        assert!(status.contains(part), "{status}");
    }
    c.ok("serial_write", r#"{"data":"xy"}"#);
    c.ok("input.key", r#"{"code":4,"pressed":true}"#);
    c.ok("input.pointer", r#"{"x":12,"y":34,"scroll":-1}"#);
    c.rpc("input.pointer", r#"{"x":65536,"y":34}"#, "E_INVALID_PARAMS");
    c.ok("shutdown", r#"{"mode":"acpi"}"#);
    c.ok("shutdown", r#"{"mode":"force"}"#);
    c.rpc("vm_resume", "null", "E_VM_STATE");
    drop(server);
    let m = Arc::into_inner(h).unwrap().into_machine().unwrap();
    assert!(m.is_stopped() && m.acpi_pm().sci_asserted().unwrap());
    assert_eq!(m.terminal().unwrap(), VcpuRunControl::Shutdown);
    assert_eq!(input(&m, 0x3fd), 0x61);
    assert_eq!([input(&m, 0x3f8), input(&m, 0x3f8)], *b"xy");
    assert_eq!(input(&m, 0x3fd), 0x60);
}

#[test]
fn framing_concurrency_and_drop_join() {
    let (addr, h, server) = endpoint(machine(Arc::default()));
    for _ in 0..3 {
        Client::connect(&addr).ok("ping", "null")
    }
    let mut c = Client::connect(&addr);
    c.0.get_mut().write_all(b"bad\n").unwrap();
    assert!(c.line().contains("E_INVALID_JSON"));
    c.0.get_mut()
        .write_all(&vec![b'x'; MAX_LINE_BYTES + 1])
        .unwrap();
    c.0.get_mut().write_all(b"\n").unwrap();
    assert!(c.line().contains("E_LINE_TOO_LONG"));
    c.ok("ping", "null");
    let clients = std::thread::scope(|s| {
        let workers: Vec<_> = (0..4)
            .map(|_| {
                s.spawn(|| {
                    let mut client = Client::connect(&addr);
                    client.ok("ping", "null");
                    client
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|w| w.join().unwrap())
            .collect::<Vec<_>>()
    });
    c.0.get_mut().write_all(b"{").unwrap();
    let start = Instant::now();
    drop(server);
    let elapsed = start.elapsed();
    eprintln!("control drop with five open clients: {elapsed:?}");
    assert!(elapsed < Duration::from_millis(250));
    assert_eq!(Arc::strong_count(&h), 1);
    for mut client in clients {
        assert_eq!(client.0.read_line(&mut String::new()).unwrap(), 0);
    }
    drop(c);
    let mut rebound = ControlServer::start(addr, h).unwrap();
    rebound.stop().unwrap();
    rebound.stop().unwrap();
}

struct Image(PathBuf);
impl Drop for Image {
    fn drop(&mut self) {
        if self.0.exists() {
            fs::remove_file(&self.0).unwrap()
        }
    }
}
#[test]
fn snapshot_published_once_restores_memory_and_pending_rx() {
    let m = machine(Arc::default());
    m.memory().write_gpa(Gpa(1234), &[42]).unwrap();
    let (addr, h, server) = endpoint(m);
    let mut c = Client::connect(&addr);
    c.rpc("input.key", r#"{"code":4,"pressed":true}"#, "E_NO_INPUT");
    c.ok("vm_resume", "null");
    c.ok("vm_pause", "null");
    c.ok("serial.write", r#"{"data":"q"}"#);
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.debug/tmp");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("ipc-snap-{}", std::process::id()));
    assert!(!path.exists());
    let image = Image(path);
    let params = format!(
        r#"{{"path":"{}"}}"#,
        image.0.to_str().unwrap().replace('\\', "/")
    );
    let reply = c.rpc("vm_snapshot_save", &params, r#""ok":true"#);
    let len = fs::metadata(&image.0).unwrap().len();
    assert!(len > 4 << 20 && reply.contains(&format!(r#""bytes":{len}"#)));
    c.rpc("vm_snapshot_save", &params, "E_VM_STATE");
    assert_eq!(h.status().state, "paused");
    drop(server);
    let mut restored = machine(Arc::default());
    restored
        .restore(&mut File::open(&image.0).unwrap())
        .unwrap();
    let mut byte = [0];
    restored.memory().read_gpa(Gpa(1234), &mut byte).unwrap();
    assert_eq!(byte, [42]);
    assert_eq!(input(&restored, 0x3f8), b'q');
}

// Block both CPUs in a scripted exit until cancellation, without polling.
struct WaitPort(Mutex<mpsc::Receiver<()>>, mpsc::Sender<()>);
impl IoPortHandler for WaitPort {
    fn io_read(&self, _: u16, _: &mut [u8]) -> BusAccessResult {
        self.1.send(()).unwrap();
        self.0.lock().unwrap().recv_timeout(TIMEOUT).unwrap();
        BusAccessResult::Handled
    }
    fn io_write(&self, _: u16, _: &[u8]) -> BusAccessResult {
        BusAccessResult::Unmapped
    }
}
struct Cancel(Arc<dyn VcpuCanceller>, mpsc::Sender<()>);
impl VcpuCanceller for Cancel {
    fn vcpu_id(&self) -> u32 {
        self.0.vcpu_id()
    }
    fn cancel(&self) -> Result<(), VmmError> {
        self.1
            .send(())
            .map_err(|e| VmmError::Device(e.to_string()))?;
        self.0.cancel()
    }
}
#[test]
fn force_and_reboot_cancel_every_running_cpu() {
    for (method, params, why) in [
        ("shutdown", r#"{"mode":"force"}"#, VcpuRunControl::Shutdown),
        ("reboot", "null", VcpuRunControl::Reboot),
    ] {
        let (wake, wait) = mpsc::channel();
        let (started, entered) = mpsc::channel();
        let hv = Arc::new(Recorder {
            inner: MockHypervisorVm::with_scripted_exits(vec![VcpuExitReason::IoPort(IoAccess {
                port: 0x999,
                size: 1,
                direction: IoDirection::Read,
                data: 0,
                instruction_len: 1,
            })]),
            wrap_vcpu: Some(Box::new(move |mut h| {
                h.canceller = Arc::new(Cancel(h.canceller, wake.clone()));
                h
            })),
            ..Default::default()
        });
        let m = machine(hv.clone());
        m.bus()
            .register_io(0x999, 1, Arc::new(WaitPort(Mutex::new(wait), started)))
            .unwrap();
        let (addr, h, server) = endpoint(m);
        let mut c = Client::connect(&addr);
        c.ok("vm_resume", "null");
        for _ in 0..2 {
            entered.recv_timeout(TIMEOUT).unwrap();
        }
        c.rpc("status", "null", r#""vm_exits":2"#);
        c.ok(method, params);
        assert_eq!(hv.cancelled.load(Ordering::SeqCst), 3);
        drop(server);
        let m = Arc::into_inner(h).unwrap().into_machine().unwrap();
        assert_eq!(m.terminal().unwrap(), why);
    }
}

#[test]
fn virtio_control_over_ipc_and_short_lifecycle_names() {
    let mut m = machine(Arc::default());
    m.attach_virtio_gpu(fyrun_devices::virtio::GpuDisplayConfig {
        width: 640,
        height: 480,
        scanouts: 1,
    })
    .unwrap();
    m.attach_virtio_keyboard().unwrap();
    m.attach_virtio_tablet().unwrap();
    let (addr, h, server) = endpoint(m);
    let mut c = Client::connect(&addr);
    c.rpc("display.info", "null", r#""active":false"#);
    c.rpc("display.screenshot", r#"{"path":"unused"}"#, "E_NO_DISPLAY");
    c.ok("input.key", r#"{"code":30,"pressed":true}"#);
    c.ok("input.pointer", r#"{"x":1,"y":2,"scroll":-300}"#);
    c.rpc(
        "input.pointer",
        r#"{"x":1,"y":2,"buttons":8}"#,
        "E_INVALID_PARAMS",
    );
    c.ok("serial.write", r#"{"data":"stop"}"#);
    c.ok("ping", r#"{"method":"stop"}"#);
    c.rpc("status", "null", r#""state":"paused""#);
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.debug/tmp");
    fs::create_dir_all(&dir).unwrap();
    let path = Image(dir.join(format!("ipc-virtio-{}", std::process::id())));
    let params = format!(
        r#"{{"path":"{}"}}"#,
        path.0.to_str().unwrap().replace('\\', "/")
    );
    c.ok("snapshot.save", &params);
    c.rpc("vm.snapshot.save", &params, "E_VM_STATE");
    c.ok("stop", "null");
    assert_eq!(h.status().state, "stopped");
    drop(server);
}
