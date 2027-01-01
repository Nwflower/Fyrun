mod common;

use common::MockControl;
use fyrun_control::{
    protocol::*,
    session::{ControlSession, SessionEnd, SessionMode},
};
use serde_json::{Value, json};
use std::{
    io::{self, ErrorKind, Read, Write},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

struct Native {
    base: MockControl,
    hub: ControlEventHub,
    hwnd: Option<u64>,
    window_gen: Option<u64>,
    fail_acpi: bool,
    suspend: Option<PersistentSuspendInfo>,
}

impl Native {
    fn new() -> Self {
        Self {
            base: MockControl::new(),
            hub: ControlEventHub::default(),
            hwnd: Some(197124),
            window_gen: None,
            fail_acpi: false,
            suspend: None,
        }
    }
}

impl ControlHandler for Native {
    fn status(&self) -> StatusSnapshot {
        self.base.status()
    }
    fn info(&self) -> VmInfoSnapshot {
        self.base.info()
    }
    fn forwards(&self) -> Vec<PortForwardInfo> {
        self.base.forwards()
    }
    fn shutdown_acpi(&self) -> Result<(), ControlError> {
        self.base.shutdown_acpi()?;
        if self.fail_acpi {
            return Err(ControlError::vm_state("ACPI unavailable"));
        }
        Ok(())
    }
    fn shutdown_force(&self) -> Result<(), ControlError> {
        self.base.shutdown_force()
    }
    fn serial_write(&self, data: &[u8]) -> Result<(), ControlError> {
        self.base.serial_write(data)?;
        self.hub.publish_hotkey("serial", "F2");
        Ok(())
    }
    fn capabilities(&self) -> Vec<String> {
        [
            CAP_DISPLAY_FIRST_FRAME,
            CAP_DISPLAY_WINDOW_STATE,
            CAP_INPUT_HOTKEY,
            CAP_VM_LOAD_STATE,
            CAP_MEMORY_PRIORITY_HIGH,
        ]
        .map(String::from)
        .into()
    }
    fn persistent_suspend_info(&self) -> Option<PersistentSuspendInfo> {
        self.suspend.clone()
    }
    fn display_info(&self) -> Option<DisplayInfoSnapshot> {
        self.base.display_info()
    }
    fn display_window_snapshot(&self) -> Option<(DisplayWindowState, Option<u64>)> {
        let state = DisplayWindowState {
            window_created: true,
            fullscreen: false,
            hwnd: self.hwnd,
        };
        Some((state, self.window_gen))
    }
    fn display_window_state(&self) -> Option<DisplayWindowState> {
        panic!("split window state read")
    }
    fn display_window_gen(&self) -> Option<u64> {
        panic!("split generation read")
    }
    fn events_since(&self, cursor: u64) -> (Vec<ControlEvent>, u64) {
        self.hub.events_since(cursor)
    }
}

fn frame() -> DisplayFirstFrameEvent {
    DisplayFirstFrameEvent {
        width: 1920,
        height: 1080,
        frame_count: 1,
        window_created: true,
        fullscreen_presented: true,
    }
}

fn key(name: &str) -> ControlEvent {
    ControlEvent::InputHotkey(InputHotkeyEvent {
        action: "native_exit_menu".into(),
        hotkey: name.into(),
    })
}

fn lines(out: &[u8]) -> Vec<Value> {
    assert_eq!(out.last(), Some(&b'\n'));
    std::str::from_utf8(out)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn ipc(handler: &dyn ControlHandler, input: &str) -> Vec<Value> {
    let mut output = Vec::new();
    let end = ControlSession::new(SessionMode::Ipc, 42)
        .serve_stream(
            &mut input.as_bytes(),
            &mut output,
            handler,
            &AtomicBool::new(false),
        )
        .unwrap();
    assert_eq!(end, SessionEnd::Eof);
    lines(&output)
}

const PROBE: &str = r#"{"id":1,"method":"hello"}
{"id":2,"method":"info"}
{"id":3,"method":"display.info"}
"#;

#[test]
fn legacy_handler_keeps_exact_payloads_and_only_ready_is_unsolicited() {
    let h = MockControl::new();
    assert_eq!(h.events_since(98), (vec![], 98));
    assert_eq!(
        ipc(&h, PROBE),
        [
            json!({"event":"ready","protocol":1,"pid":42,"forwards":h.forwards()}),
            json!({"id":1,"result":{"protocol":1,"version":env!("CARGO_PKG_VERSION"),"pid":std::process::id()}}),
            json!({"id":2,"result":h.info()}),
            json!({"id":3,"result":{"width":1920,"height":1080,"active":true,"frame_count":60}}),
        ]
    );
}

#[test]
fn display_info_uses_atomic_window_snapshot_for_both_session_paths() {
    let mut h = Native::new();
    let mut expected = ipc(&h.base, PROBE);
    for line in &mut expected[1..=2] {
        line["result"]["capabilities"] = json!([
            "display.first_frame",
            "display.window_state",
            "input.hotkey",
            "vm.load_state",
            "memory.priority_high"
        ]);
    }
    expected[3]["result"]["window_created"] = json!(true);
    expected[3]["result"]["fullscreen"] = json!(false);
    h.hwnd = None;
    assert_eq!(ipc(&h, PROBE), expected);
    h.window_gen = Some(u64::MAX);
    expected[3]["result"]["window_gen"] = json!(u64::MAX);
    assert_eq!(ipc(&h, PROBE), expected);
    for hwnd in [197124, u64::MAX] {
        h.hwnd = Some(hwnd);
        expected[3]["result"]["hwnd"] = json!(hwnd);
        assert_eq!(ipc(&h, PROBE), expected);
        assert_eq!(ipc(&h, &PROBE.replace("method", "cmd")), expected);
    }
    h.suspend = Some(PersistentSuspendInfo {
        supported: false,
        reason: Some("DriverBug::CaptureReplay".into()),
    });
    for line in &mut expected[1..=2] {
        line["result"]["persistent_suspend"] = json!({
            "supported": false,
            "reason": "DriverBug::CaptureReplay",
        });
    }
    assert_eq!(ipc(&h, PROBE), expected);
}

#[test]
fn event_wire_is_flat_ordered_and_escapes_untrusted_text() {
    let first = r#"{"event":"display.first_frame","width":1920,"height":1080,"frame_count":1,"window_created":true,"fullscreen_presented":true}"#;
    assert_eq!(format_display_first_frame_event(&frame()), first);
    assert_eq!(
        format_control_event(&ControlEvent::DisplayFirstFrame(frame())),
        first
    );
    let hotkey = InputHotkeyEvent {
        action: "native_exit_menu".into(),
        hotkey: "Ctrl+Shift+F".into(),
    };
    let line = r#"{"event":"input.hotkey","action":"native_exit_menu","hotkey":"Ctrl+Shift+F"}"#;
    assert_eq!(format_input_hotkey_event(&hotkey), line);
    assert_eq!(
        format_control_event(&ControlEvent::InputHotkey(hotkey)),
        line
    );
    let escaped = format_input_hotkey_event(&InputHotkeyEvent {
        action: "a\"\n".into(),
        hotkey: "\\键".into(),
    });
    assert_eq!(
        escaped,
        r#"{"event":"input.hotkey","action":"a\"\n","hotkey":"\\键"}"#
    );
}

#[test]
fn two_clients_advance_independently_and_first_frame_stays_in_sequence() {
    let hub = ControlEventHub::new();
    assert_eq!(hub.events_since(0), (vec![], 0));
    hub.publish_hotkey("native_exit_menu", "F1");
    let (a, cursor_a) = hub.events_since(0);
    assert_eq!(a, [key("F1")]);
    assert!(hub.publish_first_frame(frame()));
    assert!(!hub.publish_first_frame(DisplayFirstFrameEvent {
        width: 1,
        ..frame()
    }));
    hub.publish_hotkey("native_exit_menu", "F2");
    let (b, cursor_b) = hub.events_since(0);
    assert_eq!(
        b,
        [
            key("F1"),
            ControlEvent::DisplayFirstFrame(frame()),
            key("F2")
        ]
    );
    assert_eq!(cursor_b, 3);
    assert_eq!(hub.events_since(cursor_a), (b[1..].to_vec(), cursor_b));
    assert_eq!(hub.events_since(cursor_b), (vec![], cursor_b));
    assert_eq!(hub.events_since(u64::MAX), (vec![], u64::MAX));
}

#[test]
fn concurrent_publishers_choose_one_first_frame() {
    let hub = ControlEventHub::new();
    let start = std::sync::Barrier::new(4);
    thread::scope(|scope| {
        let workers = [1, 2, 3, 4].map(|width| {
            let hub = &hub;
            let start = &start;
            scope.spawn(move || {
                let candidate = DisplayFirstFrameEvent { width, ..frame() };
                start.wait();
                hub.publish_first_frame(candidate.clone())
                    .then_some(candidate)
            })
        });
        let winners: Vec<_> = workers
            .into_iter()
            .filter_map(|w| w.join().unwrap())
            .collect();
        assert_eq!(winners.len(), 1);
        assert_eq!(
            hub.events_since(0),
            (vec![ControlEvent::DisplayFirstFrame(winners[0].clone())], 1)
        );
    });
}

#[test]
fn eviction_replays_sticky_frame_once_for_each_fresh_connection() {
    let h = Native::new();
    assert_eq!(DEFAULT_EVENT_RING_CAPACITY, 64);
    assert!(h.hub.publish_first_frame(frame()));
    for i in 0..70 {
        assert!(h.hub.publish_hotkey("native_exit_menu", i.to_string()));
    }
    assert!(!h.hub.publish_first_frame(frame()));
    let retained: Vec<_> = (6..70).map(|i| key(&i.to_string())).collect();
    assert_eq!(h.events_since(1), (retained.clone(), 71));
    let (events, next) = h.events_since(0);
    assert_eq!(events[0], ControlEvent::DisplayFirstFrame(frame()));
    assert_eq!(events[1..], retained);
    assert_eq!(next, 71);
    assert_eq!(h.events_since(next), (vec![], next));
    let a = ipc(&h, "");
    assert_eq!(a, ipc(&h, ""));
    assert_eq!(a.len(), 66);
    assert_eq!(a[1]["event"], "display.first_frame");
    assert_eq!(a[2]["hotkey"], "6");
    assert_eq!(a[65]["hotkey"], "69");
}

#[test]
fn minimal_ring_and_rejected_oversized_input_preserve_cursor() {
    let hub = ControlEventHub::with_capacity(0);
    hub.publish_hotkey("native_exit_menu", "F1");
    hub.publish_hotkey("native_exit_menu", "F2");
    assert!(!hub.publish_hotkey("a".repeat(MAX_LINE_BYTES), "F3"));
    assert_eq!(hub.events_since(0), (vec![key("F2")], 2));
}

struct IdleClient {
    idle: mpsc::Sender<()>,
    published: mpsc::Receiver<()>,
    wakeup: ErrorKind,
    out: Vec<u8>,
    flushed: usize,
    reads: usize,
}

impl Read for IdleClient {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.reads += 1;
        if self.reads == 1 {
            assert_eq!(self.flushed, 1);
            self.idle.send(()).unwrap();
            self.published.recv_timeout(Duration::from_secs(5)).unwrap();
            return Err(self.wakeup.into());
        }
        assert_eq!(self.reads, 2);
        // No request has been sent. Both events must already be visible.
        assert_eq!(self.flushed, 3);
        b"{\"method\":\"quit\"}\n".as_slice().read(buf)
    }
}

impl Write for IdleClient {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.out.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.flushed += 1;
        assert_eq!(lines(&self.out).len(), self.flushed);
        Ok(())
    }
}

#[test]
fn idle_client_receives_background_events_before_its_first_request() {
    for wakeup in [
        ErrorKind::WouldBlock,
        ErrorKind::TimedOut,
        ErrorKind::Interrupted,
    ] {
        let h = Native::new();
        let (idle, reader) = mpsc::channel();
        let (done, published) = mpsc::channel();
        let mut client = IdleClient {
            idle,
            published,
            wakeup,
            out: Vec::new(),
            flushed: 0,
            reads: 0,
        };
        thread::scope(|scope| {
            let hub = &h.hub;
            scope.spawn(move || {
                reader.recv_timeout(Duration::from_secs(5)).unwrap();
                assert!(hub.publish_first_frame(frame()));
                assert!(hub.publish_hotkey("native_exit_menu", "Ctrl+Shift+F"));
                done.send(()).unwrap();
            });
            let end = ControlSession::new(SessionMode::Ipc, 42)
                .serve_duplex(&mut client, &h, &AtomicBool::new(false))
                .unwrap();
            assert_eq!(end, SessionEnd::Quit);
        });
        let out = lines(&client.out);
        assert_eq!(client.flushed, 4);
        assert_eq!(out[0]["event"], "ready");
        assert_eq!(out[1]["event"], "display.first_frame");
        assert_eq!(out[2]["event"], "input.hotkey");
        assert_eq!(out[3], json!({"id":null,"result":{"ok":true}}));
    }
}

#[test]
fn events_follow_the_read_batch_unless_quit_ends_it() {
    let batch = r#"{"method":"serial.write","params":{"data":"hi"}}
{"method":"ping"}
"#;
    let out = ipc(&Native::new(), batch);
    assert_eq!(out.len(), 4);
    assert_eq!(out[1]["result"]["bytes"], 2);
    assert_eq!(out[2]["result"]["pong"], true);
    assert_eq!(
        out[3],
        json!({"event":"input.hotkey","action":"serial","hotkey":"F2"})
    );

    let mut output = Vec::new();
    let input = format!("{batch}{{\"method\":\"quit\"}}\n");
    let end = ControlSession::new(SessionMode::Ipc, 42)
        .serve_stream(
            &mut input.as_bytes(),
            &mut output,
            &Native::new(),
            &AtomicBool::new(false),
        )
        .unwrap();
    assert_eq!(end, SessionEnd::Quit);
    assert_eq!(
        lines(&output)[3..],
        [json!({"id":null,"result":{"ok":true}})]
    );
}

#[test]
fn stop_or_write_failure_interrupts_a_pending_batch_before_any_request() {
    struct Writer<'a> {
        stop: &'a AtomicBool,
        out: Vec<u8>,
        fail: bool,
    }
    impl Write for Writer<'_> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.out.write(&buf[..buf.len().min(11)])
        }
        fn flush(&mut self) -> io::Result<()> {
            if lines(&self.out).len() == 2 {
                if self.fail {
                    return Err(ErrorKind::BrokenPipe.into());
                }
                self.stop.store(true, Ordering::Release);
            }
            Ok(())
        }
    }

    let h = Native::new();
    h.hub.publish_first_frame(frame());
    h.hub.publish_hotkey("native_exit_menu", "F1");
    for fail in [true, false] {
        let stop = AtomicBool::new(false);
        let mut writer = Writer {
            stop: &stop,
            out: vec![],
            fail,
        };
        let mut input = b"{\"method\":\"stop\"}\n".as_slice();
        let end = ControlSession::new(SessionMode::Stdio, 42).serve_stream(
            &mut input,
            &mut writer,
            &h,
            &stop,
        );
        let out = lines(&writer.out);
        assert_eq!(out[1]["event"], "display.first_frame");
        if fail {
            assert_eq!(end.unwrap_err().kind(), ErrorKind::BrokenPipe);
            assert_eq!(out.len(), 2);
        } else {
            assert_eq!(end.unwrap(), SessionEnd::Stopped);
            assert_eq!(
                out[2..],
                [json!({"event":"state","state":"stopped","reason":"halted"})]
            );
        }
        assert_eq!(h.base.force.load(Ordering::Acquire), 0);
    }
}

#[test]
fn acpi_errors_never_escalate_and_only_explicit_force_or_stop_forces() {
    for fail_acpi in [false, true] {
        let h = Native {
            fail_acpi,
            ..Native::new()
        };
        let out = ipc(
            &h,
            r#"{"method":"shutdown"}
{"method":"shutdown","params":{"mode":"acpi"}}
"#,
        );
        assert_eq!(out.len(), 3);
        for reply in &out[1..] {
            if fail_acpi {
                assert_eq!(reply["error"]["code"], "E_VM_STATE");
            } else {
                assert_eq!(reply["result"]["mode"], "acpi");
            }
        }
        assert_eq!(h.base.acpi.load(Ordering::Acquire), 2);
        assert_eq!(h.base.force.load(Ordering::Acquire), 0);
        let out = ipc(
            &h,
            r#"{"method":"shutdown","params":{"mode":"force"}}
{"method":"stop"}
"#,
        );
        assert_eq!(out.len(), 3);
        for reply in &out[1..] {
            assert_eq!(reply["result"]["mode"], "force");
        }
        assert_eq!(h.base.acpi.load(Ordering::Acquire), 2);
        assert_eq!(h.base.force.load(Ordering::Acquire), 2);
    }
}
