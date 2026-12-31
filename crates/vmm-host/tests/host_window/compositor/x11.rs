use super::*;
use std::io::{BufRead, BufReader};

const LIMIT: Duration = Duration::from_secs(8);
const TEST: &str = "host_window::compositor::x11::focus_out_and_server_disconnect";

fn line(child: &mut ContainedProcess, prefix: &str) -> String {
    let pipe = child.take_stdout().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let prefix = prefix.to_owned();
    std::thread::spawn(move || {
        let mut reported = false;
        for line in BufReader::new(pipe).lines().map_while(Result::ok) {
            if !reported && line.starts_with(&prefix) {
                tx.send(line).unwrap();
                reported = true;
            }
        }
    });
    rx.recv_timeout(LIMIT).unwrap()
}

#[test]
#[ignore = "requires Xvfb, libX11 with IO exit handlers and python3"]
fn focus_out_and_server_disconnect() {
    if std::env::var_os("REIMS_X11_CHILD").is_some() {
        exercise_display();
        return;
    }
    let mut server = ContainedProcess::spawn(
        ProcessSpec::new("Xvfb")
            .args([
                "-displayfd",
                "1",
                "-nolisten",
                "tcp",
                "-noreset",
                "-nolock",
                "-screen",
                "0",
                "320x240x24",
            ])
            .capture_output(true),
    )
    .unwrap();
    let number: u16 = line(&mut server, "").parse().unwrap();
    let mut client = ContainedProcess::spawn(
        ProcessSpec::new("/usr/bin/env")
            .args([
                "WAYLAND_DISPLAY=",
                "REIMS_X11_CHILD=1",
                &format!("DISPLAY=:{number}"),
            ])
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--ignored", "--nocapture"])
            .capture_output(true),
    )
    .unwrap();
    assert_eq!(line(&mut client, "focus-released"), "focus-released");
    server.terminate().unwrap();
    let status = client.wait_timeout(LIMIT).unwrap();
    if status != Some(0) {
        let mut err = String::new();
        if status.is_some() {
            client
                .take_stderr()
                .unwrap()
                .read_to_string(&mut err)
                .unwrap();
        }
        panic!("display worker {status:?}: {err}");
    }
}

fn exercise_display() {
    let guest = Arc::new(Guest::default());
    let window = WindowThread::spawn(config(&guest)).unwrap();
    let start = Instant::now();
    while guest.frames.load(SeqCst) < 3 {
        assert!(start.elapsed() < LIMIT);
        std::thread::sleep(Duration::from_millis(10));
    }
    // A separate client injects KeyPress, ButtonPress, then FocusOut using
    // the selected masks. No physical keyboard or session focus is disturbed.
    let script = r#"
from ctypes import *
x=CDLL("libX11.so.6")
x.XOpenDisplay.restype=c_void_p
d=c_void_p(x.XOpenDisplay(None))
assert d
x.XDefaultRootWindow.restype=c_ulong
root=c_ulong(x.XDefaultRootWindow(d))
r,p,n=c_ulong(),c_ulong(),c_uint()
kids=POINTER(c_ulong)()
assert x.XQueryTree(d,root,byref(r),byref(p),byref(kids),byref(n))
assert n.value==1
w=c_ulong(kids[0])
for kind,detail,mask in [(2,38,1),(4,1,4),(10,0,1<<21)]:
    event=(c_long*24)()
    event[0]=kind
    event[4]=w.value
    event[10]=detail<<32
    assert x.XSendEvent(d,w,0,c_long(mask),byref(event))
x.XSync(d,0)
x.XCloseDisplay(d)
"#;
    let mut sender =
        ContainedProcess::spawn(ProcessSpec::new("python3").args(["-I", "-B", "-c", script]))
            .unwrap();
    assert_eq!(sender.wait_timeout(LIMIT).unwrap(), Some(0));
    while guest.events.lock().unwrap().len() < 4 {
        assert!(start.elapsed() < LIMIT);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(matches!(
        guest.events.lock().unwrap().as_slice(),
        [
            UiInputEvent::Key {
                code: 30,
                pressed: true
            },
            UiInputEvent::Pointer { buttons: 1, .. },
            UiInputEvent::Key {
                code: 30,
                pressed: false
            },
            UiInputEvent::Pointer { buttons: 0, .. }
        ]
    ));
    println!("focus-released");
    assert_eq!(window.join().unwrap(), WindowOutcome::Closed);
    assert_eq!(guest.closed.load(SeqCst), 1);
}
