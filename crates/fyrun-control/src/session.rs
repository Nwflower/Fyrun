//! One control connection. The host owns timeouts, accept policy and worker lifetime.

use crate::protocol::{
    ControlHandler, LineAccumulator, format_control_event, format_error_response,
    format_ready_event, format_stopped_event, handle_request_line,
};
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{Error, IgnoredAny, MapAccess, Visitor},
};
use serde_json::{Value, json};
use std::{
    borrow::Cow,
    io::{self, ErrorKind, Read, Write},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionMode {
    /// Each IPC client can continue to query a stopped machine.
    Ipc,
    /// The sole stdio client receives a terminal state event.
    Stdio,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEnd {
    Eof,
    Quit,
    Stopped,
}

/// One instance per connection. Configure bounded or nonblocking I/O before serving.
pub struct ControlSession {
    mode: SessionMode,
    pid: u32,
    ready_sent: bool,
    event_cursor: u64,
}

impl ControlSession {
    pub fn new(mode: SessionMode, pid: u32) -> Self {
        Self {
            mode,
            pid,
            ready_sent: false,
            event_cursor: 0,
        }
    }

    /// Optionally publish synchronously before moving the session into a stdio worker.
    pub fn send_ready(
        &mut self,
        writer: &mut impl Write,
        handler: &dyn ControlHandler,
    ) -> io::Result<()> {
        if !self.ready_sent {
            send(writer, format_ready_event(self.pid, &handler.forwards()))?;
            self.ready_sent = true;
        }
        Ok(())
    }

    /// Serve separate input and output handles in request order.
    pub fn serve_stream<R: Read, W: Write>(
        self,
        reader: &mut R,
        writer: &mut W,
        handler: &dyn ControlHandler,
        stopping: &AtomicBool,
    ) -> io::Result<SessionEnd> {
        self.run(writer, |_, buf| reader.read(buf), handler, stopping)
    }

    /// Serve a single bidirectional socket or redirected stdio without cloning or locking it.
    pub fn serve_duplex<S: Read + Write>(
        self,
        stream: &mut S,
        handler: &dyn ControlHandler,
        stopping: &AtomicBool,
    ) -> io::Result<SessionEnd> {
        self.run(stream, S::read, handler, stopping)
    }

    fn flush_pending_events(
        &mut self,
        writer: &mut impl Write,
        handler: &dyn ControlHandler,
        stop_reason: &impl Fn() -> Option<&'static str>,
    ) -> io::Result<Option<&'static str>> {
        if let Some(reason) = stop_reason() {
            return Ok(Some(reason));
        }
        let (events, next) = handler.events_since(self.event_cursor);
        for event in events {
            send(writer, format_control_event(&event))?;
            if let Some(reason) = stop_reason() {
                return Ok(Some(reason));
            }
        }
        // Replay can skip evicted sequences. Commit the handler's cursor only
        // after the batch succeeds. A failed write ends this session permanently.
        self.event_cursor = next;
        Ok(None)
    }

    fn run<W: Write>(
        mut self,
        stream: &mut W,
        mut read: impl FnMut(&mut W, &mut [u8]) -> io::Result<usize>,
        handler: &dyn ControlHandler,
        stopping: &AtomicBool,
    ) -> io::Result<SessionEnd> {
        self.send_ready(stream, handler)?;
        let mut lines = LineAccumulator::new();
        let mut buf = [0; 4096];
        let mode = self.mode;
        let stop_reason = || {
            let stopped = stopping.load(Ordering::Acquire);
            match mode {
                SessionMode::Ipc => stopped.then_some("halted"),
                SessionMode::Stdio => handler
                    .stop_reason()
                    .or_else(|| stopped.then_some("halted")),
            }
        };

        let reason = loop {
            // The first pass follows ready, later passes follow a full read
            // batch or the idle sleep. Never interleave events inside a reply.
            if let Some(reason) = self.flush_pending_events(stream, handler, &stop_reason)? {
                break reason;
            }
            let n = match read(stream, &mut buf) {
                Ok(0) => return Ok(SessionEnd::Eof),
                Ok(n) => n,
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                    ) =>
                {
                    if let Some(reason) =
                        self.flush_pending_events(stream, handler, &stop_reason)?
                    {
                        break reason;
                    }
                    // Nonblocking stdio and test transports can return immediately.
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(e) => return Err(e),
            };

            // A single read can contain many requests. Never dispatch the tail
            // after a failed write, quit, or a stop triggered by an earlier RPC.
            let mut sent = Ok(());
            let mut quit = false;
            let mut stopped = None;
            lines.push(&buf[..n], |line| {
                if sent.is_err() || quit || stopped.is_some() {
                    return;
                }
                stopped = stop_reason();
                if stopped.is_some() {
                    return;
                }
                let reply = match line {
                    Ok(line) => dispatch(line, handler, &mut quit),
                    Err(()) => format_error_response(
                        Value::Null,
                        "E_LINE_TOO_LONG",
                        "request exceeds 64 KiB",
                    ),
                };
                sent = send(stream, reply);
            });
            sent?;
            if quit {
                return Ok(SessionEnd::Quit);
            }
            if let Some(reason) = stopped {
                break reason;
            }
        };
        if self.mode == SessionMode::Stdio {
            send(stream, format_stopped_event(reason))?;
        }
        Ok(SessionEnd::Stopped)
    }
}

#[derive(Serialize)]
struct Request<'a> {
    #[serde(skip_serializing_if = "Value::is_null")]
    id: Value,
    method: Cow<'a, str>,
    #[serde(skip_serializing_if = "Value::is_null")]
    params: Value,
    #[serde(skip)]
    literal_method: bool,
    #[serde(skip)]
    literal_params: bool,
}

// serde_json borrows literal strings and owns decoded escapes. Preserve that
// distinction for short aliases: an escaped "method" key must not activate stop.
#[derive(Deserialize)]
struct Text<'a>(#[serde(borrow)] Cow<'a, str>);

struct Envelope;

impl<'de> Visitor<'de> for Envelope {
    type Value = Request<'de>;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a control request object")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
        let (mut id, mut method, mut params) = (None, None, None);
        let (mut literal_method, mut literal_params) = (false, true);
        while let Some(Text(key)) = map.next_key()? {
            let literal = matches!(key, Cow::Borrowed(_));
            match key.as_ref() {
                "id" if id.is_none() => id = Some(map.next_value()?),
                "method" | "cmd" if method.is_none() => {
                    literal_method = literal;
                    method = Some(map.next_value::<Text>()?.0);
                }
                "params" | "args" if params.is_none() => {
                    literal_params = literal;
                    params = Some(map.next_value()?);
                }
                "id" => return Err(M::Error::duplicate_field("id")),
                "method" | "cmd" => return Err(M::Error::duplicate_field("method")),
                "params" | "args" => return Err(M::Error::duplicate_field("params")),
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Request {
            id: id.unwrap_or_default(),
            method: method.ok_or_else(|| M::Error::missing_field("method"))?,
            params: params.unwrap_or_default(),
            literal_method,
            literal_params,
        })
    }
}

fn parse(line: &str) -> serde_json::Result<Request<'_>> {
    let mut decoder = serde_json::Deserializer::from_str(line);
    let request = decoder.deserialize_map(Envelope)?;
    decoder.end()?;
    Ok(request)
}

fn dispatch(line: &str, handler: &dyn ControlHandler, quit: &mut bool) -> String {
    // Most requests already use the core wire format. Escapes can encode a
    // field name, so they must also take the structural compatibility path.
    if line.trim_start().starts_with('{')
        && !line.contains('\\')
        && ![
            r#""cmd""#,
            r#""args""#,
            r#""stop""#,
            r#""snapshot.save""#,
            r#""quit""#,
        ]
        .iter()
        .any(|key| line.contains(key))
    {
        return handle_request_line(line, handler);
    }

    let mut req = match parse(line) {
        Ok(req) => req,
        Err(e) => {
            return format_error_response(
                Value::Null,
                "E_INVALID_JSON",
                format!("malformed JSON request: {e}"),
            );
        }
    };
    let empty = req.params.is_null() || req.params.as_object().is_some_and(|p| p.is_empty());
    match req.method {
        // Existing servers expand only literal short method names.
        Cow::Borrowed("stop") if req.literal_method && empty => {
            if !req.literal_params {
                return format_error_response(
                    Value::Null,
                    "E_INVALID_JSON",
                    "ambiguous stop parameters",
                );
            }
            req.method = "shutdown".into();
            req.params = json!({"mode": "force"});
        }
        Cow::Borrowed("snapshot.save") if req.literal_method => {
            req.method = "vm.snapshot.save".into()
        }
        Cow::Borrowed("quit") if req.literal_method => {
            if !empty {
                return format_error_response(
                    req.id,
                    "E_INVALID_PARAMS",
                    "quit takes no parameters",
                );
            }
            *quit = true;
            return json!({"id": req.id, "result": {"ok": true}}).to_string();
        }
        _ => {}
    }
    match serde_json::to_string(&req) {
        Ok(canonical) => handle_request_line(&canonical, handler),
        Err(e) => format_error_response(req.id, "E_INTERNAL", format!("serialize request: {e}")),
    }
}

fn send(writer: &mut impl Write, mut line: String) -> io::Result<()> {
    line.push('\n');
    let mut bytes = line.as_bytes();
    let start = Instant::now();
    while !bytes.is_empty() {
        let n = retry(start, || writer.write(bytes))?;
        if n == 0 {
            return Err(ErrorKind::WriteZero.into());
        }
        bytes = &bytes[n..];
    }
    retry(start, || writer.flush())
}

fn retry<T>(start: Instant, mut operation: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        if start.elapsed() >= Duration::from_millis(250) {
            return Err(ErrorKind::TimedOut.into());
        }
        match operation() {
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
                thread::sleep(Duration::from_millis(2));
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_only_envelope_fields() {
        let req =
            parse(r#"{"id":["cmd",3],"c\u006dd":"serial.write","args":{"data":"quit"}}"#).unwrap();
        assert_eq!(
            serde_json::to_value(req).unwrap(),
            json!({"id":["cmd",3],"method":"serial.write","params":{"data":"quit"}})
        );
    }

    #[test]
    fn null_and_escaped_duplicates_still_count_as_fields() {
        for input in [
            r#"{"id":null,"id":1,"cmd":"quit"}"#,
            r#"{"method":"stop","c\u006dd":"ping"}"#,
            r#"{"cmd":"stop","args":null,"params":null}"#,
            r#"{"cmd":"quit"}{}"#,
        ] {
            assert!(parse(input).is_err(), "{input}");
        }
    }
}
