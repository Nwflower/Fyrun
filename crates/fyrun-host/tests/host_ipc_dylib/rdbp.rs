#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]

use fyrun_host::rdbp::{ChannelState, Worker, WorkerEndpoint, sha256_hex};
use fyrun_host::{IpcAddress, IpcListener, IpcStream, WaitOutcome};
use fyrun_types::{
    RDBP_ABI_MAJOR, RDBP_ABI_MINOR, RdbpDescriptor as D, RdbpDeviceKind, RdbpHandshake,
    rdbp_features,
};
use std::io::{self, ErrorKind};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(8);
fn hello() -> RdbpHandshake {
    RdbpHandshake {
        abi_major: RDBP_ABI_MAJOR,
        abi_minor: RDBP_ABI_MINOR,
        plugin_id: "reims.echo".into(),
        plugin_version: "1.0".into(),
        kind: RdbpDeviceKind::Vsock,
        features: rdbp_features::PRIVATE_SHM_COPY | rdbp_features::BATCH_DOORBELL,
        queue_count: 2,
        ring_depth: 16,
        arena_bytes: 4096,
        worker_pid: 0,
    }
}
fn address(name: &str) -> IpcAddress {
    #[cfg(windows)]
    {
        IpcAddress::local(name).unwrap()
    }
    #[cfg(target_os = "linux")]
    {
        // Cargo runs tests from the crate directory. Keep the AF_UNIX path below 108 bytes.
        let dir = std::path::Path::new("../../.debug/tmp");
        std::fs::create_dir_all(dir).unwrap();
        IpcAddress::UnixSocket(dir.join(name))
    }
}
fn launch(mode: &str) -> io::Result<Worker> {
    static HASH: OnceLock<String> = OnceLock::new();
    let path = std::env::current_exe()?;
    let hash = if mode == "wrong" {
        "0".repeat(64)
    } else {
        HASH.get_or_init(|| sha256_hex(&path).unwrap()).clone()
    };
    let name = format!("rdbp-{}-{mode}", std::process::id());
    Worker::launch(
        &path,
        &hash,
        [
            "--exact",
            "host_ipc_dylib::rdbp::child_endpoint",
            "--skip",
            &name,
        ],
        &address(&name),
        hello(),
        77,
        TIMEOUT,
    )
}

#[test]
fn child_endpoint() {
    let Some(name) = std::env::args().find(|v| v.starts_with("rdbp-")) else {
        return;
    };
    let mut hs = hello();
    if name.ends_with("-bad") {
        hs.plugin_id = "other.plugin".into();
    }
    // SAFETY: Only the test supervisor supplies this endpoint and fresh resources.
    let mut peer = unsafe { WorkerEndpoint::connect(&address(&name), hs, TIMEOUT) }.unwrap();
    assert_eq!(
        peer.wait_submission(TIMEOUT).unwrap(),
        WaitOutcome::Signaled
    );
    let (d, data) = peer.try_request().unwrap().unwrap();
    if name.ends_with("-eof") {
        drop(peer);
        std::thread::sleep(TIMEOUT);
        return;
    }
    if name.ends_with("-kill") {
        peer.signal().unwrap();
        std::thread::sleep(TIMEOUT);
        return;
    }
    assert_eq!(d.epoch, 77);
    assert_eq!(d.device_data, [0x5a; 24]);
    assert_eq!(data, b"guest");
    for invalid in [
        D { epoch: 76, ..d },
        D {
            offset: u64::MAX,
            ..d
        },
        D { offset: 4095, ..d },
        D { length: 257, ..d },
        D { offset: 256, ..d },
        D { queue_id: 2, ..d },
        D { queue_id: 1, ..d },
        D {
            request_id: d.request_id + 16,
            ..d
        },
        D { region_id: 1, ..d },
    ] {
        peer.publish(invalid).unwrap();
    }
    let reply = D {
        status: 42,
        length: 4,
        ..d
    };
    peer.write_payload(&reply, b"host").unwrap();
    peer.publish(reply).unwrap();
    peer.publish(reply).unwrap();
    peer.signal().unwrap();

    assert_eq!(
        peer.wait_submission(TIMEOUT).unwrap(),
        WaitOutcome::Signaled
    );
    for n in 0..16 {
        let (d, data) = peer.try_request().unwrap().unwrap();
        assert_eq!(data, [n; 256]);
        peer.publish(d).unwrap();
    }
    assert!(peer.try_request().unwrap().is_none());
    peer.signal().unwrap();
    std::thread::sleep(TIMEOUT);
}

#[test]
fn authenticated_batch_and_untrusted_completions() {
    let mut worker = launch("roundtrip").unwrap();
    assert_ne!(worker.pid(), std::process::id());
    assert_eq!(worker.poll_health().unwrap(), ChannelState::Ready);
    assert!(worker.submit(D::default(), &[1; 257]).is_err());
    let d = worker
        .submit(
            D {
                device_data: [0x5a; 24],
                opcode: 5,
                ..D::default()
            },
            b"guest",
        )
        .unwrap();
    assert_eq!(
        worker.wait_completion(TIMEOUT).unwrap(),
        WaitOutcome::Signaled
    );
    for _ in 0..9 {
        assert_eq!(
            worker.try_complete().unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }
    assert_eq!(
        worker.try_complete().unwrap(),
        Some((
            D {
                status: 42,
                length: 4,
                ..d
            },
            b"host".to_vec()
        ))
    );
    assert_eq!(
        worker.try_complete().unwrap_err().kind(),
        ErrorKind::InvalidData
    );
    assert!(worker.try_complete().unwrap().is_none());
    let mut ids = Vec::new();
    for n in 0..16 {
        ids.push(worker.enqueue(D::default(), &[n; 256]).unwrap());
    }
    assert_ne!(ids[0].request_id, d.request_id);
    assert_eq!(
        worker.enqueue(D::default(), &[]).unwrap_err().kind(),
        ErrorKind::WouldBlock
    );
    assert_eq!(
        worker.wait_completion(Duration::ZERO).unwrap(),
        WaitOutcome::TimedOut
    );
    worker.flush().unwrap();
    assert_eq!(
        worker.wait_completion(TIMEOUT).unwrap(),
        WaitOutcome::Signaled
    );
    for (n, d) in ids.into_iter().enumerate() {
        assert_eq!(
            worker.try_complete().unwrap(),
            Some((d, vec![n as u8; 256]))
        );
    }
    worker.shutdown().unwrap();
    assert!(worker.take_failed().is_empty());
    assert_reaped(worker.pid());
}

#[test]
fn refuses_wrong_artifact_or_handshake() {
    assert_eq!(
        launch("wrong").err().unwrap().kind(),
        ErrorKind::PermissionDenied
    );
    assert_eq!(launch("bad").err().unwrap().kind(), ErrorKind::InvalidData);
}

#[test]
fn rejects_different_kernel_peer() {
    let addr = address(&format!("rdbp-{}-identity", std::process::id()));
    let listener = IpcListener::bind(&addr).unwrap();
    let _client = IpcStream::connect(&addr, TIMEOUT).unwrap();
    let stream = listener.accept_timeout(TIMEOUT).unwrap().unwrap();
    assert_eq!(stream.peer_pid().unwrap(), std::process::id());
    let child = fyrun_host::ContainedProcess::spawn(
        fyrun_host::ProcessSpec::new(std::env::current_exe().unwrap())
            .args(["--exact", "host_ipc_dylib::rdbp::child_endpoint"]),
    )
    .unwrap();
    assert_eq!(
        stream.verify_peer(&child).unwrap_err().kind(),
        ErrorKind::PermissionDenied
    );
}

#[cfg(windows)]
fn process(pid: u32, access: u32) -> std::os::windows::io::OwnedHandle {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    // SAFETY: The test owns the contained child and requests only terminate or wait access.
    let raw = unsafe { windows_sys::Win32::System::Threading::OpenProcess(access, 0, pid) };
    assert!(!raw.is_null());
    // SAFETY: Successful OpenProcess handed us a fresh handle.
    unsafe { OwnedHandle::from_raw_handle(raw) }
}
#[cfg(windows)]
fn kill(pid: u32) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Threading::{PROCESS_TERMINATE, TerminateProcess};
    let child = process(pid, PROCESS_TERMINATE);
    // SAFETY: Only terminate this test's contained child.
    assert_ne!(unsafe { TerminateProcess(child.as_raw_handle(), 17) }, 0);
}
#[cfg(windows)]
fn assert_reaped(pid: u32) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Threading::{PROCESS_SYNCHRONIZE, WaitForSingleObject};
    let child = process(pid, PROCESS_SYNCHRONIZE);
    // SAFETY: The supervisor retains the process object even after termination.
    assert_eq!(unsafe { WaitForSingleObject(child.as_raw_handle(), 0) }, 0);
}
#[cfg(target_os = "linux")]
fn kill(pid: u32) {
    unsafe extern "C" {
        #[link_name = "kill"]
        fn kill_process(pid: i32, signal: i32) -> i32;
    }
    // SAFETY: The supervisor owns this live, unreaped child PID.
    assert_eq!(unsafe { kill_process(pid as i32, 9) }, 0);
}
#[cfg(target_os = "linux")]
fn assert_reaped(pid: u32) {
    assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
}

#[test]
fn crash_and_live_peer_eof_fail_inflight_and_reap() {
    for mode in ["kill", "eof"] {
        let mut worker = launch(mode).unwrap();
        let d = worker.submit(D::default(), b"in flight").unwrap();
        if mode == "kill" {
            assert_eq!(
                worker.wait_completion(TIMEOUT).unwrap(),
                WaitOutcome::Signaled
            );
            kill(worker.pid());
        }
        let start = Instant::now();
        while worker.poll_health().unwrap() == ChannelState::Ready {
            assert!(start.elapsed() < TIMEOUT);
            std::thread::sleep(Duration::from_millis(3));
        }
        assert_eq!(worker.state(), ChannelState::Degraded);
        assert_eq!(worker.take_failed(), [d.request_id]);
        assert!(worker.take_failed().is_empty());
        assert_eq!(
            worker.submit(D::default(), &[]).unwrap_err().kind(),
            ErrorKind::BrokenPipe
        );
        assert_reaped(worker.pid());
    }
}
