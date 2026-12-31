mod wire;
use fyrun_host::{ContainedProcess, ProcessSpec, window::*};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::{
    fs::FileExt,
    net::{UnixListener, UnixStream},
};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
};
use std::time::{Duration, Instant};
use wire::{Args, Request, next};

#[derive(Default)]
struct Guest {
    events: Mutex<Vec<UiInputEvent>>,
    closed: AtomicUsize,
    stop: Arc<AtomicBool>,
    frames: AtomicUsize,
}
impl WindowFrameSource for Guest {
    fn latest_frame(&self) -> Option<FrameSnapshot> {
        self.frames.fetch_add(1, SeqCst);
        Some(FrameSnapshot {
            width: 1,
            height: 1,
            generation: 1,
            rgba: Arc::new(vec![1, 2, 3, 4]),
        })
    }
}
impl WindowInputSink for Guest {
    fn pointer(&self, x: u32, y: u32, buttons: u8) {
        self.events
            .lock()
            .unwrap()
            .push(UiInputEvent::Pointer { x, y, buttons });
    }
    fn scroll(&self, delta: i32) {
        self.events
            .lock()
            .unwrap()
            .push(UiInputEvent::Scroll(delta));
    }
    fn key(&self, code: u16, pressed: bool) {
        self.events
            .lock()
            .unwrap()
            .push(UiInputEvent::Key { code, pressed });
    }
}
fn config(g: &Arc<Guest>) -> WindowConfig {
    let close = g.clone();
    WindowConfig {
        title: "Reims test".into(),
        initial_width: 64,
        initial_height: 64,
        frame_source: g.clone(),
        input_sink: g.clone(),
        agent_cursor: Default::default(),
        stop: g.stop.clone(),
        on_close: Box::new(move || {
            close.closed.fetch_add(1, SeqCst);
        }),
    }
}

#[test]
#[ignore = "requires an interactive Linux display"]
fn live_display_stop() {
    let g = Arc::new(Guest::default());
    let window = WindowThread::spawn(config(&g)).unwrap();
    let start = Instant::now();
    while g.frames.load(SeqCst) < 3 && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(10));
    }
    window.stop();
    assert_eq!(window.join().unwrap(), WindowOutcome::Stopped);
    assert!(g.frames.load(SeqCst) >= 3);
    assert_eq!(g.closed.load(SeqCst), 0);
}

fn request(s: &mut UnixStream, id: u32, op: u16) -> Vec<u8> {
    let mut bytes = vec![0; 8];
    s.read_exact(&mut bytes).unwrap();
    bytes.resize(u16::from_le_bytes([bytes[6], bytes[7]]) as usize, 0);
    s.read_exact(&mut bytes[8..]).unwrap();
    let event = next(&mut bytes.as_slice()).unwrap().unwrap();
    assert_eq!((event.object, event.opcode), (id, op));
    bytes[8..].to_vec()
}
fn words(s: &mut UnixStream, id: u32, op: u16, body: &[u32]) {
    assert_eq!(
        request(s, id, op),
        body.iter()
            .flat_map(|n| n.to_le_bytes())
            .collect::<Vec<_>>()
    );
}
fn send(s: &mut UnixStream, id: u32, op: u16, body: &[u32]) {
    s.write_all(&Request::new(id, op).words(body).encode().unwrap())
        .unwrap();
}
fn receive_pool(s: &mut UnixStream, id: u8, size: u8) -> File {
    #[repr(C)]
    struct Iov {
        base: *mut u8,
        len: usize,
    }
    #[repr(C)]
    struct Msg {
        name: *mut u8,
        namelen: u32,
        iov: *mut Iov,
        count: usize,
        control: *mut u8,
        len: usize,
        flags: i32,
    }
    // SAFETY: Linux LP64 recvmsg signature.
    unsafe extern "C" {
        fn recvmsg(fd: i32, msg: *mut Msg, flags: i32) -> isize;
    }
    let mut buf = [0; 16];
    let mut control = [0u64; 3];
    let mut iov = Iov {
        base: buf.as_mut_ptr(),
        len: buf.len(),
    };
    let mut msg = Msg {
        name: std::ptr::null_mut(),
        namelen: 0,
        iov: &mut iov,
        count: 1,
        control: control.as_mut_ptr().cast(),
        len: 24,
        flags: 0,
    };
    // SAFETY: One writable iovec and aligned ancillary storage, MSG_CMSG_CLOEXEC.
    let n = unsafe { recvmsg(s.as_raw_fd(), &mut msg, 0x40000000) };
    assert!(n > 0);
    assert_eq!(msg.len, 24);
    assert_eq!(control[..2], [20, 0x100000001]);
    // SAFETY: This SCM_RIGHTS message installed exactly one owned descriptor.
    let file = unsafe { File::from_raw_fd(control[2] as i32) };
    s.read_exact(&mut buf[n as usize..]).unwrap();
    assert_eq!(buf, [5, 0, 0, 0, 0, 0, 16, 0, id, 0, 0, 0, size, 0, 0, 0]);
    assert_eq!(file.metadata().unwrap().len(), u64::from(size));
    file
}

fn serve(mut socket: UnixStream, modern: bool) {
    let s = &mut socket;
    s.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
    words(s, 1, 1, &[2]);
    words(s, 1, 0, &[3]);
    let globals = [
        ("wl_compositor", 4, 4),
        ("wl_shm", 1, 5),
        ("xdg_wm_base", 1, 6),
        ("wl_seat", if modern { 8 } else { 1 }, 10),
    ];
    for (name, v, id) in globals {
        s.write_all(
            &Request::new(2, 0)
                .words(&[id + 100])
                .string(name)
                .unwrap()
                .words(&[v])
                .encode()
                .unwrap(),
        )
        .unwrap();
    }
    send(s, 3, 0, &[123]);
    send(s, 1, 1, &[3]);
    for (name, v, id) in globals {
        if id == 10 {
            words(s, 4, 0, &[7]);
            words(s, 6, 2, &[8, 7]);
            words(s, 8, 1, &[9]);
            assert_eq!(Args(&request(s, 9, 2)).string().unwrap(), "Reims test");
        }
        let body = request(s, 2, 0);
        let mut args = Args(&body);
        assert_eq!(args.word().unwrap(), id + 100);
        assert_eq!(args.string().unwrap(), name);
        assert_eq!((args.word().unwrap(), args.word().unwrap()), (v, id));
    }
    words(s, 7, 6, &[]);
    send(s, 6, 0, &[99]);
    send(s, 10, 0, &[3]);
    words(s, 6, 3, &[99]);
    words(s, 10, 0, &[11]);
    words(s, 10, 1, &[12]);
    send(s, 9, 0, &[2, 2, 0]);
    send(s, 8, 0, &[101]);
    words(s, 8, 4, &[101]);
    let file = receive_pool(s, 13, 32);
    words(s, 13, 0, &[14, 0, 2, 2, 8, 0]);
    words(s, 13, 0, &[15, 16, 2, 2, 8, 0]);
    words(s, 13, 1, &[]);
    for (id, offset) in [(14, 0), (15, 16)] {
        if id == 15 {
            send(s, 8, 0, &[102]);
            words(s, 8, 4, &[102]);
        }
        words(s, 7, 1, &[id, 0, 0]);
        words(s, 7, 9, &[0, 0, 2, 2]);
        words(s, 7, 6, &[]);
        let mut pixels = [0; 16];
        file.read_exact_at(&mut pixels, offset).unwrap();
        assert_eq!(pixels.as_slice(), [3, 2, 1, 255].repeat(4));
    }
    send(s, 14, 0, &[]);
    send(s, 11, 2, &[0, 256, 256]);
    send(s, 11, 3, &[1, 2, 0x110, 1]);
    if modern {
        for _ in 0..2 {
            send(s, 11, 9, &[0, (-60i32) as u32]);
            send(s, 11, 4, &[3, 0, (-2560i32) as u32]);
            send(s, 11, 5, &[]);
        }
        for _ in 0..10 {
            send(s, 11, 4, &[3, 0, 256]);
            send(s, 11, 5, &[]);
        }
    } else {
        send(s, 11, 4, &[3, 0, (-2560i32) as u32]);
    }
    send(s, 12, 3, &[4, 5, 30, 1]);
    send(s, 12, 2, &[6, 7]);
    send(s, 11, 1, &[7, 7]);
    if modern {
        send(s, 11, 3, &[1, 2, 0x110, 1]);
        send(s, 12, 3, &[4, 5, 30, 1]);
        send(s, 10, 0, &[0]);
        words(s, 11, 1, &[]);
        words(s, 12, 0, &[]);
        send(s, 12, 3, &[4, 5, 30, 1]); // stale proxy
        s.write_all(
            &Request::new(2, 0)
                .words(&[99])
                .string("wl_output")
                .unwrap()
                .words(&[4])
                .encode()
                .unwrap(),
        )
        .unwrap();
        let body = request(s, 2, 0);
        let mut args = Args(&body);
        assert_eq!(args.word().unwrap(), 99);
        assert_eq!(args.string().unwrap(), "wl_output");
        assert_eq!((args.word().unwrap(), args.word().unwrap()), (3, 16));
        send(s, 16, 3, &[2]);
        send(s, 7, 0, &[16]);
        words(s, 7, 8, &[2]);
        words(s, 14, 0, &[]);
        words(s, 15, 0, &[]);
        let scaled = receive_pool(s, 17, 128);
        words(s, 17, 0, &[18, 0, 4, 4, 16, 0]);
        words(s, 17, 0, &[19, 64, 4, 4, 16, 0]);
        words(s, 17, 1, &[]);
        words(s, 7, 1, &[18, 0, 0]);
        words(s, 7, 9, &[0, 0, 4, 4]);
        words(s, 7, 6, &[]);
        let mut pixels = [0; 64];
        scaled.read_exact_at(&mut pixels, 0).unwrap();
        assert_eq!(pixels.as_slice(), [3, 2, 1, 255].repeat(16));
        send(s, 10, 0, &[1]);
        words(s, 10, 0, &[20]);
        send(s, 20, 2, &[1, 384, 128]);
    }
    send(s, 9, 1, &[]);
}

#[test]
fn mock_wayland() {
    for modern in [false, true] {
        if let Ok(value) = std::env::var("REIMS_TEST_WAYLAND_CLIENT")
            && (value == "modern") != modern
        {
            continue;
        }
        exercise(modern);
    }
}

fn exercise(modern: bool) {
    // Run the client in a contained test process to avoid changing the test runner's environment.
    if std::env::var_os("REIMS_TEST_WAYLAND_CLIENT").is_some() {
        let guest = Arc::new(Guest::default());
        assert_eq!(
            run_display_window(config(&guest)).unwrap(),
            WindowOutcome::Closed
        );
        assert_eq!(guest.closed.load(SeqCst), 1);
        let pointer = |buttons| UiInputEvent::Pointer {
            x: 16383,
            y: 16383,
            buttons,
        };
        let key = |pressed| UiInputEvent::Key { code: 30, pressed };
        let mut expected = vec![pointer(0), pointer(1), UiInputEvent::Scroll(1)];
        if modern {
            expected.push(UiInputEvent::Scroll(-1));
        }
        expected.extend([key(true), key(false), pointer(0)]);
        if modern {
            expected.extend([
                pointer(1),
                key(true),
                pointer(0),
                key(false),
                UiInputEvent::Pointer {
                    x: 24575,
                    y: 8191,
                    buttons: 0,
                },
            ]);
        }
        assert_eq!(*guest.events.lock().unwrap(), expected);
        return;
    }
    let dir =
        std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/proc/self/cwd/../../.debug".into());
    std::fs::create_dir_all(&dir).unwrap();
    let path = format!("{dir}/reims-mock-wayland-{}", std::process::id());
    let listener = UnixListener::bind(&path).unwrap();
    struct SocketPath<'a>(&'a str);
    impl Drop for SocketPath<'_> {
        fn drop(&mut self) {
            if let Err(err) = std::fs::remove_file(self.0) {
                eprintln!("mock socket cleanup: {err}");
            }
        }
    }
    let cleanup = SocketPath(&path);
    listener.set_nonblocking(true).unwrap();
    let mut child = ContainedProcess::spawn(
        ProcessSpec::new("/usr/bin/env")
            .args([
                "DISPLAY=",
                if modern {
                    "REIMS_TEST_WAYLAND_CLIENT=modern"
                } else {
                    "REIMS_TEST_WAYLAND_CLIENT=legacy"
                },
                &format!("WAYLAND_DISPLAY={path}"),
            ])
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", "host_window::compositor::mock_wayland"]),
    )
    .unwrap();
    let start = Instant::now();
    let socket = loop {
        match listener.accept() {
            Ok((socket, _)) => break socket,
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    && start.elapsed() < Duration::from_secs(5) =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => panic!("mock accept: {e}"),
        }
    };
    drop(cleanup);
    serve(socket, modern);
    assert_eq!(child.wait_timeout(Duration::from_secs(5)).unwrap(), Some(0));
}

mod x11;
