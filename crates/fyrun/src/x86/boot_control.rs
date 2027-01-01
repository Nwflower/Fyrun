//! Control Plane RPC v1 adapter for `fyrun boot`, decorating `MachineControlHandle`
//! with shared `AgentCursorState` updates on successful `input.pointer` requests.

use super::boot_window::{BootWindowHandles, spawn_boot_window};
use crate::shared::native_mode::WindowArgs;
use std::sync::{Arc, Mutex, atomic::AtomicBool};
use std::time::Instant;

use fyrun_control::protocol::{
    CAP_DISPLAY_FIRST_FRAME, CAP_DISPLAY_WINDOW_STATE, CAP_INPUT_HOTKEY, CAP_MEMORY_PRIORITY_HIGH,
    CAP_VM_LOAD_STATE, ControlEndpointSpec, ControlError, ControlEvent, ControlEventHub,
    ControlHandler, DisplayInfoSnapshot, DisplayWindowState, PortForwardInfo, StatusSnapshot,
    VmInfoSnapshot,
};
use fyrun_host::IpcAddress;
use fyrun_host::net::BoundPortForward;
use fyrun_host::window::{AgentCursorState, WindowThread};
use fyrun_machine_x86::{ControlServer, MachineControlHandle, X86NativeWindow};
use fyrun_types::VmmError;

/// Converts bound host port forwards into Control Plane wire payloads.
pub(crate) fn to_forward_infos(forwards: &[BoundPortForward]) -> Vec<PortForwardInfo> {
    forwards
        .iter()
        .map(|pf| PortForwardInfo {
            proto: pf.proto.to_owned(),
            host: pf.host.clone(),
            guest: pf.guest,
        })
        .collect()
}

/// Decorates [`MachineControlHandle`] so RPC pointer actions drive the host window overlay.
pub(crate) struct BootControlHandler {
    inner: Arc<MachineControlHandle>,
    agent_cursor: Arc<Mutex<AgentCursorState>>,
    events: Arc<ControlEventHub>,
    window: Option<WindowThread>,
    native_window: Option<Arc<X86NativeWindow>>,
    capabilities: Vec<String>,
}

impl BootControlHandler {
    pub fn new(
        inner: Arc<MachineControlHandle>,
        display: Option<(String, BootWindowHandles)>,
        args: &WindowArgs,
        priority: bool,
        stop: Arc<AtomicBool>,
        escape: Arc<AtomicBool>,
    ) -> Result<Arc<Self>, VmmError> {
        Self::build(
            inner,
            display,
            None,
            Arc::new(Mutex::new(AgentCursorState::default())),
            args,
            priority,
            stop,
            escape,
        )
    }

    pub fn with_native_window(
        inner: Arc<MachineControlHandle>,
        display: Option<(String, BootWindowHandles)>,
        native_window: Option<Arc<X86NativeWindow>>,
        agent_cursor: Arc<Mutex<AgentCursorState>>,
        args: &WindowArgs,
        priority: bool,
        stop: Arc<AtomicBool>,
        escape: Arc<AtomicBool>,
    ) -> Result<Arc<Self>, VmmError> {
        Self::build(
            inner,
            display,
            native_window,
            agent_cursor,
            args,
            priority,
            stop,
            escape,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build(
        inner: Arc<MachineControlHandle>,
        display: Option<(String, BootWindowHandles)>,
        native_window: Option<Arc<X86NativeWindow>>,
        agent_cursor: Arc<Mutex<AgentCursorState>>,
        args: &WindowArgs,
        priority: bool,
        stop: Arc<AtomicBool>,
        escape: Arc<AtomicBool>,
    ) -> Result<Arc<Self>, VmmError> {
        let events = Arc::new(ControlEventHub::new());
        let mut capabilities = vec![CAP_VM_LOAD_STATE.into()];
        if priority {
            capabilities.push(CAP_MEMORY_PRIORITY_HIGH.into());
        }
        let window = if let Some(native) = &native_window {
            native.attach(inner.clone(), escape)?;
            None
        } else if let Some((title, handles)) = display {
            capabilities.extend([
                CAP_DISPLAY_WINDOW_STATE.into(),
                CAP_DISPLAY_FIRST_FRAME.into(),
            ]);
            if args.hotkey.is_some() {
                capabilities.push(CAP_INPUT_HOTKEY.into());
            }
            Some(spawn_boot_window(
                title,
                &handles,
                agent_cursor.clone(),
                stop,
                escape,
                inner.clone(),
                (args, events.clone()),
            )?)
        } else {
            None
        };
        Ok(Arc::new(Self {
            inner,
            agent_cursor,
            events,
            window,
            native_window,
            capabilities,
        }))
    }

    pub fn finish(self: Arc<Self>) -> Result<(), VmmError> {
        let this = Arc::try_unwrap(self)
            .map_err(|_| VmmError::Device("active window control clients".into()))?;
        if let Some(native) = this.native_window {
            native.finish();
        }
        if let Some(w) = this.window {
            w.stop();
            w.join()?;
        }
        Ok(())
    }
}

impl ControlHandler for BootControlHandler {
    fn capabilities(&self) -> Vec<String> {
        let mut caps = self.capabilities.clone();
        if let Some(native) = &self.native_window {
            caps.extend(native.capabilities());
        }
        caps
    }

    fn events_since(&self, cursor: u64) -> (Vec<ControlEvent>, u64) {
        if let Some(native) = &self.native_window {
            return native.events_since(cursor);
        }
        self.events.events_since(cursor)
    }

    fn display_window_state(&self) -> Option<DisplayWindowState> {
        self.display_window_snapshot().map(|(state, _)| state)
    }

    fn display_window_gen(&self) -> Option<u64> {
        self.display_window_snapshot()?.1
    }

    fn display_window_snapshot(&self) -> Option<(DisplayWindowState, Option<u64>)> {
        if let Some(native) = &self.native_window {
            return native.snapshot();
        }
        let event = self.window.as_ref()?.presentation_snapshot();
        let state = DisplayWindowState {
            window_created: event.window_created,
            fullscreen: event.fullscreen,
            hwnd: event.hwnd,
        };
        Some((state, (event.window_gen > 0).then_some(event.window_gen)))
    }

    fn status(&self) -> StatusSnapshot {
        self.inner.status()
    }

    fn info(&self) -> VmInfoSnapshot {
        self.inner.info()
    }

    fn forwards(&self) -> Vec<PortForwardInfo> {
        self.inner.forwards()
    }

    fn stop_reason(&self) -> Option<&'static str> {
        self.inner.stop_reason()
    }

    fn shutdown_acpi(&self) -> Result<(), ControlError> {
        self.inner.shutdown_acpi()
    }

    fn shutdown_force(&self) -> Result<(), ControlError> {
        self.inner.shutdown_force()
    }

    fn reboot(&self) -> Result<(), ControlError> {
        self.inner.reboot()
    }

    fn serial_write(&self, data: &[u8]) -> Result<(), ControlError> {
        self.inner.serial_write(data)
    }

    fn vm_pause(&self) -> Result<(), ControlError> {
        self.inner.vm_pause()
    }

    fn vm_resume(&self) -> Result<(), ControlError> {
        self.inner.vm_resume()
    }

    fn vm_snapshot_save(&self, path: &str) -> Result<u64, ControlError> {
        self.inner.vm_snapshot_save(path)
    }

    fn display_info(&self) -> Option<DisplayInfoSnapshot> {
        if let Some(native) = &self.native_window
            && let Some(info) = native.display_info()
        {
            return Some(info);
        }
        self.inner.display_info()
    }

    fn display_screenshot(&self, path: &str) -> Result<usize, ControlError> {
        self.inner.display_screenshot(path)
    }

    fn input_key(&self, code: u16, pressed: bool) -> Result<(), ControlError> {
        self.inner.input_key(code, pressed)
    }

    fn input_pointer(&self, x: u32, y: u32, buttons: u8, scroll: i32) -> Result<(), ControlError> {
        self.inner.input_pointer(x, y, buttons, scroll)?;
        let mut cursor = self
            .agent_cursor
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cursor.record_agent_pointer(x, y, buttons, Instant::now());
        Ok(())
    }
}

/// Starts the configured Control Plane server before `resume()` so `ready` is emitted first.
pub(crate) fn start_control_server(
    spec: &ControlEndpointSpec,
    handler: Arc<dyn ControlHandler>,
) -> Result<ControlServer, VmmError> {
    match spec {
        ControlEndpointSpec::Stdio => ControlServer::start_stdio(handler),
        ControlEndpointSpec::NamedPipe(path) => {
            ControlServer::start(IpcAddress::NamedPipe(path.clone()), handler)
        }
        ControlEndpointSpec::UnixSocket(path) => {
            ControlServer::start(IpcAddress::UnixSocket(path.into()), handler)
        }
    }
}
