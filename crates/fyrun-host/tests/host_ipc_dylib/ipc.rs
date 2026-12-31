#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
use fyrun_host::{IpcAddress, IpcListener, IpcStream};
use std::io::{ErrorKind, Read, Write};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_secs(3);
const SHORT: Duration = Duration::from_millis(25);

fn unique() -> IpcAddress {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let name = format!(
        "vmm-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    #[cfg(windows)]
    return IpcAddress::local(&name).unwrap();
    // Keep the kernel pathname below 108 bytes, even under a deep worktree root.
    #[cfg(target_os = "linux")]
    {
        let dir = std::path::Path::new("../../.debug/tmp");
        std::fs::create_dir_all(dir).unwrap();
        IpcAddress::UnixSocket(dir.join(name))
    }
}

fn bounded(stream: IpcStream) -> IpcStream {
    stream.set_read_timeout(Some(LIMIT)).unwrap();
    stream.set_write_timeout(Some(LIMIT)).unwrap();
    stream
}

fn accept(listener: &IpcListener) -> IpcStream {
    bounded(listener.accept_timeout(LIMIT).unwrap().unwrap())
}

fn send(stream: &mut IpcStream, frame: &[u8]) {
    stream
        .write_all(&(frame.len() as u32).to_be_bytes())
        .unwrap();
    stream.write_all(frame).unwrap();
    stream.flush().unwrap();
}

fn receive(stream: &mut IpcStream) -> Vec<u8> {
    let mut header = [0; 4];
    stream.read_exact(&mut header).unwrap();
    let len = u32::from_be_bytes(header) as usize;
    assert!(len <= 1024);
    let mut frame = vec![0; len];
    stream.read_exact(&mut frame).unwrap();
    frame
}

#[test]
fn timeout_then_sequential_clients() {
    let address = unique();
    let listener = IpcListener::bind(&address).unwrap();
    assert!(IpcListener::bind(&address).is_err());
    let start = Instant::now();
    assert!(listener.accept_timeout(SHORT).unwrap().is_none());
    assert!(start.elapsed() >= Duration::from_millis(15));
    for index in 0..3 {
        let mut client = bounded(IpcStream::connect(&address, LIMIT).unwrap());
        let mut server = accept(&listener);
        for body in [&[index, 0, 255][..], b"hello", b""] {
            send(&mut client, body);
            assert_eq!(receive(&mut server), body);
            send(&mut server, body);
            assert_eq!(receive(&mut client), body);
        }
    }
    drop(listener);
    #[cfg(target_os = "linux")]
    if let IpcAddress::UnixSocket(path) = address {
        assert!(!path.try_exists().unwrap());
    }
}

#[test]
fn concurrent_framed_clients() {
    let address = unique();
    let listener = IpcListener::bind(&address).unwrap();
    thread::scope(|scope| {
        for index in 0..6 {
            let address = &address;
            scope.spawn(move || {
                let mut client = bounded(IpcStream::connect(address, LIMIT).unwrap());
                let bytes = [index; 257];
                send(&mut client, &bytes);
                assert_eq!(receive(&mut client), bytes);
            });
        }
        // Keep all streams open simultaneously before sending any replies.
        let mut clients: Vec<_> = (0..6).map(|_| accept(&listener)).collect();
        for client in &mut clients {
            let frame = receive(client);
            send(client, &frame);
        }
    });
}

#[test]
fn shutdown_interrupts_pending_accept_and_stays_set() {
    for timed in [true, false] {
        let listener = Arc::new(IpcListener::bind(unique()).unwrap());
        let barrier = Arc::new(Barrier::new(2));
        let worker = {
            let listener = listener.clone();
            let barrier = barrier.clone();
            thread::spawn(move || {
                barrier.wait();
                if timed {
                    listener.accept_timeout(LIMIT)
                } else {
                    listener.accept()
                }
            })
        };
        barrier.wait();
        thread::sleep(SHORT);
        assert!(!worker.is_finished());
        let start = Instant::now();
        listener.shutdown().unwrap();
        assert!(worker.join().unwrap().unwrap().is_none());
        assert!(start.elapsed() < Duration::from_millis(250));
        listener.shutdown().unwrap();
        assert!(listener.accept_timeout(LIMIT).unwrap().is_none());
    }
}

fn timed_out(kind: ErrorKind) -> bool {
    matches!(kind, ErrorKind::TimedOut | ErrorKind::WouldBlock)
}

#[test]
fn silent_peer_read_cancellation_preserves_stream() {
    let address = unique();
    let listener = IpcListener::bind(&address).unwrap();
    let mut client = bounded(IpcStream::connect(&address, LIMIT).unwrap());
    let mut server = accept(&listener);
    assert!(server.set_read_timeout(Some(Duration::ZERO)).is_err());
    server.set_read_timeout(Some(SHORT)).unwrap();
    for _ in 0..2 {
        let err = server.read(&mut [0; 8]).unwrap_err();
        assert!(timed_out(err.kind()), "{err}");
    }
    server.set_read_timeout(Some(LIMIT)).unwrap();
    send(&mut client, b"after cancel");
    assert_eq!(receive(&mut server), b"after cancel");
}

#[test]
fn stalled_reader_bounds_write() {
    let address = unique();
    let listener = IpcListener::bind(&address).unwrap();
    let mut client = bounded(IpcStream::connect(&address, LIMIT).unwrap());
    let _silent = accept(&listener);
    client.set_write_timeout(Some(SHORT)).unwrap();
    let err = client.write_all(&vec![42; 2 * 1024 * 1024]).unwrap_err();
    assert!(timed_out(err.kind()), "{err}");
}

#[test]
fn absent_endpoint_and_invalid_addresses() {
    let start = Instant::now();
    assert!(IpcStream::connect(unique(), SHORT).is_err());
    assert!(start.elapsed() >= Duration::from_millis(15) && start.elapsed() < LIMIT);
    for bad in ["", "..", "a/b", "a\\b", "bad\0name"] {
        assert!(IpcAddress::local(bad).is_err());
    }
    for bad in [
        r"\\remote\pipe\x",
        r"\\.\pipe\",
        "wrong",
        "\\\\.\\pipe\\x\0y",
    ] {
        let addr = IpcAddress::NamedPipe(bad.into());
        assert!(IpcListener::bind(&addr).is_err());
        assert!(IpcStream::connect(&addr, SHORT).is_err());
    }
    assert!(IpcListener::bind(IpcAddress::UnixSocket("x\0y".into())).is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn drop_preserves_replacement_socket() {
    let address = unique();
    let listener = IpcListener::bind(&address).unwrap();
    let IpcAddress::UnixSocket(path) = &address else {
        unreachable!()
    };
    std::fs::remove_file(path).unwrap();
    let replacement = IpcListener::bind(&address).unwrap();
    drop(listener);
    assert!(path.exists());
    drop(replacement);
    assert!(!path.exists());
}
