mod common;

use common::MockControl;
use fyrun_control::{
    protocol::{
        ControlEndpointSpec, ControlError, ControlHandler, LineAccumulator, MAX_LINE_BYTES,
        PortForwardInfo, StatusSnapshot, VmInfoSnapshot, format_ready_event, format_stopped_event,
        handle_request_line,
    },
    session::{ControlSession, SessionEnd, SessionMode},
};
use serde_json::{Value, json};
use std::{
    io::{self, ErrorKind, Read, Write},
    sync::atomic::{AtomicBool, Ordering},
};

fn events(bytes: &[u8]) -> Vec<Value> {
    assert_eq!(bytes.last(), Some(&b'\n'));
    std::str::from_utf8(bytes)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn ipc(mut reader: impl Read, handler: &MockControl) -> (SessionEnd, Vec<Value>) {
    let mut out = Vec::new();
    let end = ControlSession::new(SessionMode::Ipc, 42)
        .serve_stream(&mut reader, &mut out, handler, &AtomicBool::new(false))
        .unwrap();
    (end, events(&out))
}

#[test]
fn ready_and_ordered_v1_replies_ignore_blanks_and_unterminated_tail() {
    let h = MockControl::new();
    let requests = [
        r#"{"method":"ping","id":18446744073709551615}"#,
        r#"{"id":"stop","method":"status","extra":{"method":"stop"}}"#,
        r#"{"method":"forward.list"}"#,
        r#"{"method":"vm.pause","id":{"method":"quit"}}"#,
        r#"{"method":"status","id":null}"#,
    ];
    let input = format!(
        "\n \t\r\n{}\r\n{{\"method\":\"stop\"}}",
        requests.join("\r\n")
    );
    let (end, replies) = ipc(input.as_bytes(), &h);
    assert_eq!(end, SessionEnd::Eof);
    assert_eq!(
        replies[0],
        json!({
            "event":"ready","pid":42,"protocol":1,
            "forwards":[{"proto":"tcp","host":"127.0.0.1:50022","guest":22}]
        })
    );
    let reference = MockControl::new();
    let expected: Vec<Value> = requests
        .iter()
        .map(|line| serde_json::from_str(&handle_request_line(line, &reference)).unwrap())
        .collect();
    assert_eq!(replies[1..], expected);
    assert_eq!(h.force.load(Ordering::Acquire), 0);
}

#[test]
fn aliases_preserve_data_and_do_not_force_stop_with_arguments() {
    let h = MockControl::new();
    let input = r#"{"id":"first","cmd":"serial.write","args":{"data":"stop\n\"method\":\"quit\""}}
{"id":{"cmd":"stop"},"method":"snapshot.save","args":{"path":"C:\\snapshot.save"}}
{"id":3,"cmd":"stop","params":{"mode":"acpi"}}
{"id":4,"method":"st\u006fp"}
{"method":"stop","params":null}
{"params":{ },"method":"stop"}
{"cmd":"stop"}
{"method":"ping"}
"#;
    let (end, replies) = ipc(input.as_bytes(), &h);
    assert_eq!(end, SessionEnd::Eof);
    assert_eq!(replies.len(), 9);
    assert_eq!(replies[1]["id"], "first");
    assert_eq!(*h.serial.lock().unwrap(), b"stop\n\"method\":\"quit\"");
    assert_eq!(
        replies[2],
        json!({"id":{"cmd":"stop"},"result":{
            "ok":true,"bytes":4096,"path":"C:\\snapshot.save"
        }})
    );
    assert_eq!(
        *h.last_snapshot.lock().unwrap(),
        Some(r"C:\snapshot.save".into())
    );
    for reply in &replies[3..5] {
        assert_eq!(reply["error"]["code"], "E_UNKNOWN_METHOD");
    }
    for reply in &replies[5..8] {
        assert_eq!(reply["result"], json!({"ok":true,"mode":"force"}));
    }
    assert_eq!(h.force.load(Ordering::Acquire), 3);
    assert_eq!(h.acpi.load(Ordering::Acquire), 0);
    assert_eq!(replies[8]["result"]["pong"], true);
}

#[test]
fn escaped_keys_and_nested_literals_cannot_activate_force_shutdown() {
    let h = MockControl::new();
    let input = r#"{"m\u0065thod":"stop","id":{"method":"stop"}}
{"method":"stop","p\u0061rams":null}
{"id":"a\"b","method":"stop","params":{}}
{"cmd":"serial.write","args":{"data":"\u0061"}}
"#;
    let (_, replies) = ipc(input.as_bytes(), &h);
    assert_eq!(replies[1]["error"]["code"], "E_UNKNOWN_METHOD");
    assert_eq!(replies[2]["error"]["code"], "E_INVALID_JSON");
    assert_eq!(replies[3]["id"], "a\"b");
    assert_eq!(replies[3]["result"]["mode"], "force");
    assert_eq!(*h.serial.lock().unwrap(), b"a");
    assert_eq!(h.force.load(Ordering::Acquire), 1);
}

#[test]
fn malformed_ambiguous_and_handler_errors_are_recoverable() {
    let h = MockControl::new();
    let input = r#"{bad
{"method":"stop"} trailing
{"method":"stop","cmd":"ping"}
{"method":"stop","params":null,"args":{}}
{"cmd":"stop","id":1,"id":2}
{"method":"stop","m\u0065thod":"ping"}
[1,"shutdown",{"mode":"force"}]
{"id":"key","cmd":"input.key","args":{"code":2,"pressed":true}}
{"id":9,"cmd":"ping"}
"#;
    let (end, replies) = ipc(input.as_bytes(), &h);
    assert_eq!(end, SessionEnd::Eof);
    assert_eq!(replies.len(), 10);
    for reply in &replies[1..8] {
        assert_eq!(reply["id"], Value::Null);
        assert_eq!(reply["error"]["code"], "E_INVALID_JSON");
    }
    assert_eq!(
        replies[8],
        json!({"id":"key","error":{
            "code":"E_NO_INPUT","message":"keyboard input device not enabled"
        }})
    );
    assert_eq!(
        replies[9],
        json!({"id":9,"result":{"ok":true,"pong":true,"protocol":1}})
    );
    assert_eq!(h.force.load(Ordering::Acquire), 0);
}

#[test]
fn quit_only_ends_this_connection_after_acknowledgement() {
    let h = MockControl::new();
    let input = r#"{"cmd":"quit","args":{"mode":"force"}}
{"id":7,"method":"quit"}
{"method":"stop"}
"#;
    let (end, replies) = ipc(input.as_bytes(), &h);
    assert_eq!(end, SessionEnd::Quit);
    assert_eq!(replies.len(), 3);
    assert_eq!(replies[1]["error"]["code"], "E_INVALID_PARAMS");
    assert_eq!(replies[2], json!({"id":7,"result":{"ok":true}}));
    assert_eq!(h.force.load(Ordering::Acquire), 0);
    assert_eq!(
        ipc(b"{\"cmd\":\"quit\"}\n".as_slice(), &h).0,
        SessionEnd::Quit
    );
}

#[test]
fn bounded_framing_at_limit_and_overflow_resynchronizes_once_per_line() {
    let h = MockControl::new();
    let ping = b"{\"method\":\"ping\"}";
    let mut prefix = ping.to_vec();
    prefix.resize(MAX_LINE_BYTES, b' ');
    prefix.push(b'\n');
    prefix.extend_from_slice(ping);
    prefix.resize(2 * MAX_LINE_BYTES + 2, b' ');
    prefix.push(b'\n');
    // Generate a long delimiter-free run without allocating it in the fixture.
    let stream = prefix
        .as_slice()
        .chain(io::repeat(b'x').take(128 * MAX_LINE_BYTES as u64))
        .chain(b"{\"method\":\"stop\"}\n{\"method\":\"ping\"}\n".as_slice());
    let (end, replies) = ipc(stream, &h);
    assert_eq!(end, SessionEnd::Eof);
    assert_eq!(replies.len(), 5);
    assert_eq!(replies[1]["result"]["pong"], true);
    for reply in &replies[2..4] {
        assert_eq!(
            reply,
            &json!({"id":null,"error":{
                "code":"E_LINE_TOO_LONG","message":"request exceeds 64 KiB"
            }})
        );
    }
    assert_eq!(replies[4]["result"]["pong"], true);
    assert_eq!(h.force.load(Ordering::Acquire), 0);
    let (_, unfinished) = ipc(io::repeat(b'x').take(MAX_LINE_BYTES as u64 + 1), &h);
    assert_eq!(unfinished.len(), 1);
}

struct Duplex<'a> {
    input: &'a [u8],
    output: Vec<u8>,
    reads: usize,
    writes: usize,
    flushes: usize,
}

impl Read for Duplex<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.reads += 1;
        match self.reads {
            2 => Err(ErrorKind::TimedOut.into()),
            3 => Err(ErrorKind::Interrupted.into()),
            4 => Err(ErrorKind::WouldBlock.into()),
            _ => self.input.read(&mut buf[..1]),
        }
    }
}

impl Write for Duplex<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.writes += 1;
        match self.writes {
            2 => Err(ErrorKind::WouldBlock.into()),
            3 => Err(ErrorKind::Interrupted.into()),
            _ => self.output.write(&buf[..buf.len().min(7)]),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flushes += 1;
        Ok(())
    }
}

#[test]
fn split_utf8_retry_partial_writes_and_synchronous_banner() {
    let mut stream = Duplex {
        input: "{\"cmd\":\"serial.write\",\"args\":{\"data\":\"你好\"}}\r\n".as_bytes(),
        output: vec![],
        reads: 0,
        writes: 0,
        flushes: 0,
    };
    let h = MockControl::new();
    let mut session = ControlSession::new(SessionMode::Stdio, 22);
    session.send_ready(&mut stream, &h).unwrap();
    assert_eq!(events(&stream.output)[0]["event"], "ready");
    let end = session
        .serve_duplex(&mut stream, &h, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(end, SessionEnd::Eof);
    assert_eq!(stream.flushes, 2);
    let replies = events(&stream.output);
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[1]["result"], json!({"ok":true,"bytes":6}));
    assert_eq!(*h.serial.lock().unwrap(), "你好".as_bytes());
}

struct StopOnRead<'a>(&'a AtomicBool);

impl Read for StopOnRead<'_> {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        assert!(!self.0.swap(true, Ordering::Release));
        Err(ErrorKind::WouldBlock.into())
    }
}

#[test]
fn cooperative_stop_wakes_on_would_block_and_only_stdio_reports_halted() {
    for mode in [SessionMode::Ipc, SessionMode::Stdio] {
        let stop = AtomicBool::new(false);
        let mut out = Vec::new();
        let end = ControlSession::new(mode, 1)
            .serve_stream(&mut StopOnRead(&stop), &mut out, &MockControl::new(), &stop)
            .unwrap();
        assert_eq!(end, SessionEnd::Stopped);
        let replies = events(&out);
        if mode == SessionMode::Stdio {
            assert_eq!(
                replies[1..],
                [json!({"event":"state","state":"stopped","reason":"halted"})]
            );
        } else {
            assert_eq!(replies.len(), 1);
        }
    }
}

#[test]
fn stop_published_during_a_reply_cancels_the_rest_of_the_batch() {
    struct StopAfterReply<'a> {
        output: Vec<u8>,
        flag: &'a AtomicBool,
    }
    impl Write for StopAfterReply<'_> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.output.write(bytes)
        }
        fn flush(&mut self) -> io::Result<()> {
            if events(&self.output).len() == 2 {
                self.flag.store(true, Ordering::Release);
            }
            Ok(())
        }
    }

    let h = MockControl::new();
    let flag = AtomicBool::new(false);
    let mut writer = StopAfterReply {
        output: vec![],
        flag: &flag,
    };
    let mut input = b"{\"method\":\"ping\"}\n{\"method\":\"stop\"}\n".as_slice();
    let end = ControlSession::new(SessionMode::Ipc, 1)
        .serve_stream(&mut input, &mut writer, &h, &flag)
        .unwrap();
    assert_eq!(end, SessionEnd::Stopped);
    assert_eq!(events(&writer.output).len(), 2);
    assert_eq!(h.force.load(Ordering::Acquire), 0);
}

struct Terminal(MockControl);

impl ControlHandler for Terminal {
    fn status(&self) -> StatusSnapshot {
        self.0.status()
    }
    fn info(&self) -> VmInfoSnapshot {
        self.0.info()
    }
    fn forwards(&self) -> Vec<PortForwardInfo> {
        self.0.forwards()
    }
    fn shutdown_acpi(&self) -> Result<(), ControlError> {
        self.0.shutdown_acpi()
    }
    fn shutdown_force(&self) -> Result<(), ControlError> {
        self.0.shutdown_force()
    }
    fn serial_write(&self, data: &[u8]) -> Result<(), ControlError> {
        self.0.serial_write(data)
    }
    fn stop_reason(&self) -> Option<&'static str> {
        (self.0.force.load(Ordering::Acquire) > 0).then_some("shutdown")
    }
}

#[test]
fn terminal_stdio_replies_before_stopped_event_but_ipc_remains_queryable() {
    for mode in [SessionMode::Stdio, SessionMode::Ipc] {
        let h = Terminal(MockControl::new());
        let mut out = Vec::new();
        let mut input = b"{\"method\":\"stop\"}\n{\"method\":\"status\"}\n".as_slice();
        let end = ControlSession::new(mode, 1)
            .serve_stream(&mut input, &mut out, &h, &AtomicBool::new(false))
            .unwrap();
        let replies = events(&out);
        assert_eq!(replies.len(), 3);
        assert_eq!(replies[1]["result"]["mode"], "force");
        if mode == SessionMode::Stdio {
            assert_eq!(end, SessionEnd::Stopped);
            assert_eq!(
                replies[2],
                json!({"event":"state","state":"stopped","reason":"shutdown"})
            );
        } else {
            assert_eq!(end, SessionEnd::Eof);
            assert_eq!(replies[2]["result"]["state"], "running");
        }
    }
}

struct Fault(ErrorKind);

impl Read for Fault {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(self.0.into())
    }
}

impl Write for Fault {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self.0 {
            ErrorKind::WriteZero => Ok(0),
            ErrorKind::BrokenPipe => Ok(buf.len()),
            kind => Err(kind.into()),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Err(self.0.into())
    }
}

#[test]
fn transport_errors_propagate_and_failed_reply_blocks_following_commands() {
    let h = MockControl::new();
    let stop = AtomicBool::new(false);
    let err = ControlSession::new(SessionMode::Ipc, 1)
        .serve_stream(
            &mut Fault(ErrorKind::ConnectionReset),
            &mut Vec::new(),
            &h,
            &stop,
        )
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::ConnectionReset);
    for kind in [
        ErrorKind::WriteZero,
        ErrorKind::BrokenPipe,
        ErrorKind::WouldBlock,
    ] {
        let mut session = ControlSession::new(SessionMode::Ipc, 1);
        session.send_ready(&mut Vec::new(), &h).unwrap();
        let mut input = b"{\"method\":\"reboot\"}\n{\"method\":\"stop\"}\n".as_slice();
        let err = session
            .serve_stream(&mut input, &mut Fault(kind), &h, &stop)
            .unwrap_err();
        let expected = if kind == ErrorKind::WouldBlock {
            ErrorKind::TimedOut
        } else {
            kind
        };
        assert_eq!(err.kind(), expected);
    }
    assert_eq!(h.reboots.load(Ordering::Acquire), 3);
    assert_eq!(h.force.load(Ordering::Acquire), 0);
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
