//! JSON-line response envelopes and optional v1 payload extensions.

use super::{
    CONTROL_PROTOCOL_VERSION, ControlEvent, DisplayFirstFrameEvent, DisplayInfoSnapshot,
    InputHotkeyEvent, MAX_LINE_BYTES, PortForwardInfo,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const CAP_DISPLAY_FIRST_FRAME: &str = "display.first_frame";
pub const CAP_DISPLAY_WINDOW_STATE: &str = "display.window_state";
pub const CAP_INPUT_HOTKEY: &str = "input.hotkey";
pub const CAP_VM_LOAD_STATE: &str = "vm.load_state";
pub const CAP_MEMORY_PRIORITY_HIGH: &str = "memory.priority_high";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayWindowState {
    pub window_created: bool,
    pub fullscreen: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hwnd: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistentSuspendInfo {
    pub supported: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Serialize)]
pub(super) struct Identity<T> {
    #[serde(flatten)]
    pub snapshot: T,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub persistent_suspend: Option<PersistentSuspendInfo>,
}

#[derive(Serialize)]
pub(super) struct DisplayResult {
    #[serde(flatten)]
    pub snapshot: DisplayInfoSnapshot,
    #[serde(flatten)]
    pub window: Option<DisplayWindowState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_gen: Option<u64>,
}

// Keep the event discriminator first regardless of serde_json map ordering.
pub fn format_display_first_frame_event(ev: &DisplayFirstFrameEvent) -> String {
    format_first_frame(ev, 0)
}

fn format_first_frame(ev: &DisplayFirstFrameEvent, window_gen: u64) -> String {
    let generation = if window_gen == 0 {
        String::new()
    } else {
        format!(r#","window_gen":{window_gen}"#)
    };
    format!(
        concat!(
            r#"{{"event":"{}"{},"width":{},"height":{},"frame_count":{},"#,
            r#""window_created":{},"fullscreen_presented":{}}}"#
        ),
        CAP_DISPLAY_FIRST_FRAME,
        generation,
        ev.width,
        ev.height,
        ev.frame_count,
        ev.window_created,
        ev.fullscreen_presented
    )
}

pub fn format_input_hotkey_event(ev: &InputHotkeyEvent) -> String {
    format!(
        r#"{{"event":"{CAP_INPUT_HOTKEY}","action":{},"hotkey":{}}}"#,
        json!(ev.action),
        json!(ev.hotkey)
    )
}

pub fn format_control_event(ev: &ControlEvent) -> String {
    match ev {
        ControlEvent::DisplayFirstFrame(frame) => format_display_first_frame_event(frame),
        ControlEvent::DisplayFirstFrameGen { event, window_gen } => {
            format_first_frame(event, *window_gen)
        }
        ControlEvent::DisplayWindowState(state) => {
            let hwnd = state
                .hwnd
                .map(|id| format!(r#","hwnd":{id}"#))
                .unwrap_or_default();
            format!(
                r#"{{"event":"{CAP_DISPLAY_WINDOW_STATE}","window_gen":{},"window_created":{},"fullscreen":{}{hwnd}}}"#,
                state.window_gen, state.window_created, state.fullscreen
            )
        }
        ControlEvent::InputHotkey(key) => format_input_hotkey_event(key),
    }
}

/// Formats the initial `ready` event emitted once the VM is ready to run.
pub fn format_ready_event(pid: u32, forwards: &[PortForwardInfo]) -> String {
    json!({
        "event": "ready",
        "protocol": CONTROL_PROTOCOL_VERSION,
        "pid": pid,
        "forwards": forwards,
    })
    .to_string()
}

/// Formats the terminal `state=stopped` event emitted when the VM stops.
pub fn format_stopped_event(reason: &str) -> String {
    json!({
        "event": "state",
        "state": "stopped",
        "reason": reason,
    })
    .to_string()
}

/// Formats a structured JSON-RPC v1 error response line.
pub fn format_error_response(id: Value, code: &str, message: impl Into<String>) -> String {
    json!({
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        }
    })
    .to_string()
}

pub(super) fn result_response(id: Value, result: Value) -> String {
    json!({
        "id": id,
        "result": result,
    })
    .to_string()
}

pub(super) fn serialize_result<T: Serialize>(id: Value, payload: &T) -> String {
    match serde_json::to_value(payload) {
        Ok(val) => result_response(id, val),
        Err(e) => format_error_response(id, "E_INTERNAL", format!("serialize response: {e}")),
    }
}

/// Incremental newline-delimited frame accumulator enforcing [`MAX_LINE_BYTES`] without unbounded growth.
pub struct LineAccumulator {
    buf: Vec<u8>,
    oversized: bool,
}

impl Default for LineAccumulator {
    fn default() -> Self {
        Self::new()
    }
}

impl LineAccumulator {
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(512),
            oversized: false,
        }
    }

    /// Feeds raw bytes and invokes `on_line` per completed line (`Err(())` if > [`MAX_LINE_BYTES`]).
    pub fn push<F>(&mut self, chunk: &[u8], mut on_line: F)
    where
        F: FnMut(Result<&str, ()>),
    {
        for &b in chunk {
            if b == b'\n' {
                if self.oversized {
                    on_line(Err(()));
                    self.oversized = false;
                    self.buf.clear();
                } else {
                    if self.buf.last() == Some(&b'\r') {
                        self.buf.pop();
                    }
                    let line = String::from_utf8_lossy(&self.buf);
                    if !line.trim().is_empty() {
                        on_line(Ok(line.as_ref()));
                    }
                    self.buf.clear();
                }
            } else if !self.oversized {
                if self.buf.len() >= MAX_LINE_BYTES {
                    self.oversized = true;
                    self.buf.clear();
                } else {
                    self.buf.push(b);
                }
            }
        }
    }
}
