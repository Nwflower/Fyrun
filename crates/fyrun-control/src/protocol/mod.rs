//! OS-agnostic Control Plane JSON-line RPC v1 parser and dispatcher.
//!
//! Wire-compatible with `Reims-Go` v1 plus extended lifecycle methods
//! (`ping`, `info`, `power_button`, `reboot`, `vm_pause`, `vm_resume`, `vm_snapshot_save`).
//! Concrete OS transports (Windows Named Pipes, Linux Unix sockets, `stdio`) live in `fyrun-host`.

use fyrun_types::{GuestArch, VmmError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

mod events;
mod wire;

pub use events::*;
pub use wire::{
    CAP_DISPLAY_FIRST_FRAME, CAP_DISPLAY_WINDOW_STATE, CAP_INPUT_HOTKEY, CAP_MEMORY_PRIORITY_HIGH,
    CAP_VM_LOAD_STATE, DisplayWindowState, LineAccumulator, PersistentSuspendInfo,
    format_control_event, format_display_first_frame_event, format_error_response,
    format_input_hotkey_event, format_ready_event, format_stopped_event,
};
use wire::{DisplayResult, Identity, result_response, serialize_result};

/// Protocol version advertised in `ready`, `hello`, and `info` payloads.
pub const CONTROL_PROTOCOL_VERSION: u32 = 1;

/// Maximum accepted JSON-line request length (64 KiB) to bound memory use.
pub const MAX_LINE_BYTES: usize = 64 * 1024;

/// Parsed `--control <spec>` transport specification (OS-agnostic validation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlEndpointSpec {
    Stdio,
    NamedPipe(String),
    UnixSocket(String),
}

impl ControlEndpointSpec {
    /// Parses `stdio`, `pipe:\\.\pipe\<name>`, or `unix:<path>`.
    pub fn parse(raw: &str) -> Result<Self, VmmError> {
        if raw == "stdio" {
            return Ok(Self::Stdio);
        }
        if let Some(pipe_path) = raw.strip_prefix("pipe:") {
            let Some(name) = pipe_path.strip_prefix(r"\\.\pipe\") else {
                return Err(VmmError::InvalidConfig(format!(
                    "invalid --control pipe path {raw:?}: expected pipe:\\\\.\\pipe\\<name>"
                )));
            };
            if name.is_empty() || name.contains('\\') || name.contains('\0') {
                return Err(VmmError::InvalidConfig(format!(
                    "invalid --control pipe name {name:?}: must be a single non-empty segment"
                )));
            }
            return Ok(Self::NamedPipe(pipe_path.to_owned()));
        }
        if let Some(unix_path) = raw.strip_prefix("unix:") {
            if unix_path.is_empty() || unix_path.contains('\0') {
                return Err(VmmError::InvalidConfig(format!(
                    "invalid --control unix path {raw:?}"
                )));
            }
            return Ok(Self::UnixSocket(unix_path.to_owned()));
        }
        Err(VmmError::InvalidConfig(format!(
            "invalid --control {raw:?}: expected 'stdio', 'pipe:\\\\.\\pipe\\<name>', or 'unix:<path>'"
        )))
    }
}

/// Active loopback port forward wire representation matching `Reims-Go` / `BoundPortForward`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortForwardInfo {
    pub proto: String,
    pub host: String,
    pub guest: u16,
}

impl PortForwardInfo {
    pub fn tcp(host_port: u16, guest_port: u16) -> Self {
        Self {
            proto: "tcp".to_owned(),
            host: format!("127.0.0.1:{host_port}"),
            guest: guest_port,
        }
    }
}

/// Snapshot of live VM telemetry returned by `status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusSnapshot {
    pub state: String,
    pub cpus: u16,
    pub memory_mib: u64,
    pub elapsed_ms: u64,
    pub vm_exits: u64,
    pub forwards: Vec<PortForwardInfo>,
}

/// Machine identity telemetry returned by `info`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmInfoSnapshot {
    pub protocol: u32,
    pub version: String,
    pub arch: GuestArch,
    pub cpus: u16,
    pub memory_mib: u64,
    pub pid: u32,
}

/// Snapshot of live display telemetry returned by `display.info`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayInfoSnapshot {
    pub width: u32,
    pub height: u32,
    pub active: bool,
    pub frame_count: u64,
}

/// Structured Control Plane RPC error returned by handler callbacks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlError {
    pub code: &'static str,
    pub message: String,
}

impl ControlError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new("E_UNSUPPORTED", message)
    }

    pub fn no_display(message: impl Into<String>) -> Self {
        Self::new("E_NO_DISPLAY", message)
    }

    pub fn no_input(message: impl Into<String>) -> Self {
        Self::new("E_NO_INPUT", message)
    }

    pub fn vm_state(message: impl Into<String>) -> Self {
        Self::new("E_VM_STATE", message)
    }
}

/// VM callbacks invoked by the OS-agnostic Control Plane dispatcher.
pub trait ControlHandler: Send + Sync {
    fn status(&self) -> StatusSnapshot;
    fn info(&self) -> VmInfoSnapshot;
    fn forwards(&self) -> Vec<PortForwardInfo>;
    fn shutdown_acpi(&self) -> Result<(), ControlError>;
    fn shutdown_force(&self) -> Result<(), ControlError>;
    fn serial_write(&self, data: &[u8]) -> Result<(), ControlError>;

    /// Advertise only extensions implemented by this machine.
    fn capabilities(&self) -> Vec<String> {
        Vec::new()
    }

    /// Read-only persistent suspend capability probe for clients to gate suspend actions.
    fn persistent_suspend_info(&self) -> Option<PersistentSuspendInfo> {
        None
    }

    fn display_window_state(&self) -> Option<DisplayWindowState> {
        None
    }

    fn display_window_gen(&self) -> Option<u64> {
        None
    }

    /// Live handlers should read the state and its generation under one lock.
    fn display_window_snapshot(&self) -> Option<(DisplayWindowState, Option<u64>)> {
        Some((self.display_window_state()?, self.display_window_gen()))
    }

    /// Return an owned batch and its high-water mark for this connection.
    fn events_since(&self, cursor: u64) -> (Vec<ControlEvent>, u64) {
        (Vec::new(), cursor)
    }

    fn reboot(&self) -> Result<(), ControlError> {
        Err(ControlError::unsupported("reboot not supported"))
    }

    fn vm_pause(&self) -> Result<(), ControlError> {
        Err(ControlError::unsupported("vm_pause not supported"))
    }

    fn vm_resume(&self) -> Result<(), ControlError> {
        Err(ControlError::unsupported("vm_resume not supported"))
    }

    fn vm_snapshot_save(&self, _path: &str) -> Result<u64, ControlError> {
        Err(ControlError::unsupported("vm_snapshot_save not supported"))
    }

    fn stop_reason(&self) -> Option<&'static str> {
        None
    }

    fn display_info(&self) -> Option<DisplayInfoSnapshot> {
        None
    }

    fn display_screenshot(&self, _path: &str) -> Result<usize, ControlError> {
        Err(ControlError::no_display("display device not enabled"))
    }

    fn input_key(&self, _code: u16, _pressed: bool) -> Result<(), ControlError> {
        Err(ControlError::no_input("keyboard input device not enabled"))
    }

    fn input_pointer(
        &self,
        _x: u32,
        _y: u32,
        _buttons: u8,
        _scroll: i32,
    ) -> Result<(), ControlError> {
        Err(ControlError::no_input("pointer input device not enabled"))
    }
}

#[derive(Deserialize)]
struct RpcRequest {
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Option<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShutdownParams {
    #[serde(default)]
    mode: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SerialWriteParams {
    data: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PathParams {
    path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InputKeyParams {
    code: u16,
    pressed: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InputPointerParams {
    x: u32,
    y: u32,
    #[serde(default)]
    buttons: u8,
    #[serde(default)]
    scroll: i32,
}

fn parse_required_params<T: for<'de> Deserialize<'de>>(
    params: Option<Value>,
    method: &str,
) -> Result<T, String> {
    let val = params.ok_or_else(|| format!("{method} requires params"))?;
    serde_json::from_value::<T>(val).map_err(|e| format!("invalid {method} params: {e}"))
}

/// Dispatches one JSON-line RPC v1 request and returns the serialized JSON response line.
pub fn handle_request_line(line: &str, handler: &dyn ControlHandler) -> String {
    if line.len() > MAX_LINE_BYTES {
        return format_error_response(
            Value::Null,
            "E_LINE_TOO_LONG",
            format!("request line exceeds {MAX_LINE_BYTES} bytes"),
        );
    }

    let req: RpcRequest = match serde_json::from_str(line) {
        Ok(r) => r,
        Err(e) => {
            return format_error_response(
                Value::Null,
                "E_INVALID_JSON",
                format!("malformed JSON request: {e}"),
            );
        }
    };

    let id = req.id.unwrap_or(Value::Null);
    match req.method.as_str() {
        "hello" => serialize_result(
            id,
            &Identity {
                snapshot: json!({
                    "protocol": CONTROL_PROTOCOL_VERSION,
                    "version": env!("CARGO_PKG_VERSION"),
                    "pid": std::process::id(),
                }),
                capabilities: handler.capabilities(),
                persistent_suspend: handler.persistent_suspend_info(),
            },
        ),
        "ping" => result_response(
            id,
            json!({
                "ok": true,
                "pong": true,
                "protocol": CONTROL_PROTOCOL_VERSION,
            }),
        ),
        "info" => serialize_result(
            id,
            &Identity {
                snapshot: handler.info(),
                capabilities: handler.capabilities(),
                persistent_suspend: handler.persistent_suspend_info(),
            },
        ),
        "status" => serialize_result(id, &handler.status()),
        "power_button" => match handler.shutdown_acpi() {
            Ok(()) => result_response(id, json!({ "ok": true, "mode": "acpi" })),
            Err(e) => format_error_response(id, e.code, e.message),
        },
        "shutdown" => dispatch_shutdown(id, req.params, handler),
        "reboot" => match handler.reboot() {
            Ok(()) => result_response(id, json!({ "ok": true })),
            Err(e) => format_error_response(id, e.code, e.message),
        },
        "serial.write" | "serial_write" => {
            match parse_required_params::<SerialWriteParams>(req.params, &req.method) {
                Ok(p) => {
                    let bytes = p.data.as_bytes();
                    match handler.serial_write(bytes) {
                        Ok(()) => result_response(id, json!({ "ok": true, "bytes": bytes.len() })),
                        Err(e) => format_error_response(id, e.code, e.message),
                    }
                }
                Err(msg) => format_error_response(id, "E_INVALID_PARAMS", msg),
            }
        }
        "forward.list" | "port_forwards" => {
            result_response(id, json!({ "forwards": handler.forwards() }))
        }
        "vm_pause" | "vm.pause" => match handler.vm_pause() {
            Ok(()) => result_response(id, json!({ "ok": true, "state": "paused" })),
            Err(e) => format_error_response(id, e.code, e.message),
        },
        "vm_resume" | "vm.resume" => match handler.vm_resume() {
            Ok(()) => result_response(id, json!({ "ok": true, "state": "running" })),
            Err(e) => format_error_response(id, e.code, e.message),
        },
        "vm_snapshot_save" | "vm.snapshot.save" => {
            match parse_required_params::<PathParams>(req.params, &req.method) {
                Ok(p) => match handler.vm_snapshot_save(&p.path) {
                    Ok(bytes) => {
                        result_response(id, json!({ "ok": true, "path": p.path, "bytes": bytes }))
                    }
                    Err(e) => format_error_response(id, e.code, e.message),
                },
                Err(msg) => format_error_response(id, "E_INVALID_PARAMS", msg),
            }
        }
        "display.info" => match handler.display_info() {
            Some(snapshot) => {
                let (window, window_gen) = handler
                    .display_window_snapshot()
                    .map_or((None, None), |(state, generation)| {
                        (Some(state), generation)
                    });
                serialize_result(
                    id,
                    &DisplayResult {
                        snapshot,
                        window,
                        window_gen,
                    },
                )
            }
            None => format_error_response(id, "E_NO_DISPLAY", "display device not enabled"),
        },
        "display.screenshot" => {
            match parse_required_params::<PathParams>(req.params, "display.screenshot") {
                Ok(p) => match handler.display_screenshot(&p.path) {
                    Ok(bytes) => {
                        result_response(id, json!({ "ok": true, "path": p.path, "bytes": bytes }))
                    }
                    Err(e) => format_error_response(id, e.code, e.message),
                },
                Err(msg) => format_error_response(id, "E_INVALID_PARAMS", msg),
            }
        }
        "input.key" => match parse_required_params::<InputKeyParams>(req.params, "input.key") {
            Ok(p) => match handler.input_key(p.code, p.pressed) {
                Ok(()) => result_response(id, json!({ "ok": true })),
                Err(e) => format_error_response(id, e.code, e.message),
            },
            Err(msg) => format_error_response(id, "E_INVALID_PARAMS", msg),
        },
        "input.pointer" => {
            match parse_required_params::<InputPointerParams>(req.params, "input.pointer") {
                Ok(p) => match handler.input_pointer(p.x, p.y, p.buttons, p.scroll) {
                    Ok(()) => result_response(id, json!({ "ok": true })),
                    Err(e) => format_error_response(id, e.code, e.message),
                },
                Err(msg) => format_error_response(id, "E_INVALID_PARAMS", msg),
            }
        }
        other => format_error_response(id, "E_UNKNOWN_METHOD", format!("unknown method: {other}")),
    }
}

fn dispatch_shutdown(id: Value, params: Option<Value>, handler: &dyn ControlHandler) -> String {
    let mode = match params {
        None | Some(Value::Null) => "acpi".to_owned(),
        Some(v) => match serde_json::from_value::<ShutdownParams>(v) {
            Ok(p) => p.mode.unwrap_or_else(|| "acpi".to_owned()),
            Err(e) => {
                return format_error_response(
                    id,
                    "E_INVALID_PARAMS",
                    format!("invalid shutdown params: {e}"),
                );
            }
        },
    };
    match mode.as_str() {
        "acpi" => match handler.shutdown_acpi() {
            Ok(()) => result_response(id, json!({ "ok": true, "mode": "acpi" })),
            Err(e) => format_error_response(id, e.code, e.message),
        },
        "force" => match handler.shutdown_force() {
            Ok(()) => result_response(id, json!({ "ok": true, "mode": "force" })),
            Err(e) => format_error_response(id, e.code, e.message),
        },
        other => format_error_response(
            id,
            "E_INVALID_PARAMS",
            format!("invalid shutdown mode {other:?}: expected 'acpi' or 'force'"),
        ),
    }
}
