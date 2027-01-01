//! Host display window bridge wiring `fyrun_host::window` to `VirtioPci` GPU + input injectors.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::shared::native_mode::WindowArgs;
use fyrun_control::protocol::{
    ControlEventHub, ControlHandler, DisplayFirstFrameEvent, DisplayWindowStateEvent,
};
use fyrun_devices::virtio::{VirtioInputInjector, VirtioPci};
use fyrun_host::window::{
    AgentCursorState, FrameSnapshot, WindowConfig, WindowFrameSource, WindowInputSink,
    WindowNativeOptions, WindowThread,
};
use fyrun_machine_x86::MachineControlHandle;
use fyrun_types::VmmError;

struct GpuFrameSource {
    gpu: Arc<VirtioPci>,
}

impl WindowFrameSource for GpuFrameSource {
    fn latest_frame(&self) -> Option<FrameSnapshot> {
        let display = match self.gpu.gpu_display(0) {
            Ok(display) => display,
            Err(e) => {
                eprintln!("[fyrun] display readback failed: {e}");
                return None;
            }
        };
        if !display.active || display.width == 0 || display.height == 0 {
            return None;
        }
        Some(FrameSnapshot {
            width: display.width,
            height: display.height,
            generation: display.frame_count,
            rgba: display.rgba,
        })
    }
}

struct VirtioWindowInputSink {
    keyboard: VirtioInputInjector,
    tablet: VirtioInputInjector,
}

impl WindowInputSink for VirtioWindowInputSink {
    fn pointer(&self, x: u32, y: u32, buttons: u8) {
        if let Err(e) = self.tablet.send_pointer(x, y, buttons) {
            eprintln!("[fyrun] tablet pointer dropped: {e}");
        }
    }

    fn scroll(&self, delta: i32) {
        if let Err(e) = self.tablet.send_scroll(delta) {
            eprintln!("[fyrun] tablet scroll dropped: {e}");
        }
    }

    fn key(&self, evdev_code: u16, pressed: bool) {
        if let Err(e) = self.keyboard.send_key(evdev_code, pressed) {
            eprintln!("[fyrun] keyboard event dropped: {e}");
        }
    }
}

struct NativeGpuFrameSource {
    control: Arc<MachineControlHandle>,
}

impl WindowFrameSource for NativeGpuFrameSource {
    fn latest_frame(&self) -> Option<FrameSnapshot> {
        let display = self.control.display_frame().ok()?;
        if !display.active || display.width == 0 || display.height == 0 {
            return None;
        }
        Some(FrameSnapshot {
            width: display.width,
            height: display.height,
            generation: display.frame_count,
            rgba: display.rgba,
        })
    }
}

struct XhciWindowInputSink {
    control: Arc<MachineControlHandle>,
    last_pointer: Mutex<(u32, u32, u8)>,
}

impl WindowInputSink for XhciWindowInputSink {
    fn pointer(&self, x: u32, y: u32, buttons: u8) {
        if let Ok(mut guard) = self.last_pointer.lock() {
            *guard = (x, y, buttons);
        }
        let _ = self.control.input_pointer(x, y, buttons, 0);
    }

    fn scroll(&self, delta: i32) {
        let (x, y, buttons) = self
            .last_pointer
            .lock()
            .map(|g| *g)
            .unwrap_or((16384, 16384, 0));
        let _ = self.control.input_pointer(x, y, buttons, delta);
    }

    fn key(&self, evdev_code: u16, pressed: bool) {
        if let Some(usage) = evdev_to_hid_usage(evdev_code) {
            let _ = self.control.input_key(u16::from(usage), pressed);
        }
    }
}

/// Translates a Linux `evdev` key code into a USB HID Keyboard Usage ID (Page 0x07).
pub(crate) fn evdev_to_hid_usage(evdev: u16) -> Option<u8> {
    Some(match evdev {
        1 => 0x29,                    // ESC
        2..=11 => (evdev + 28) as u8, // 1..9, 0 -> 0x1E..0x27
        12 => 0x2D,                   // MINUS
        13 => 0x2E,                   // EQUAL
        14 => 0x2A,                   // BACKSPACE
        15 => 0x2B,                   // TAB
        16 => 0x14,
        17 => 0x1A,
        18 => 0x08,
        19 => 0x15,
        20 => 0x17, // Q W E R T
        21 => 0x1C,
        22 => 0x18,
        23 => 0x0C,
        24 => 0x12,
        25 => 0x13, // Y U I O P
        26 => 0x2F,
        27 => 0x30,
        28 => 0x28,
        29 => 0xE0, // [ ] ENTER LCTRL
        30 => 0x04,
        31 => 0x16,
        32 => 0x07,
        33 => 0x09,
        34 => 0x0A, // A S D F G
        35 => 0x0B,
        36 => 0x0D,
        37 => 0x0E,
        38 => 0x0F, // H J K L
        39 => 0x33,
        40 => 0x34,
        41 => 0x35,
        42 => 0xE1,
        43 => 0x31, // ; ' ` LSHIFT \
        44 => 0x1D,
        45 => 0x1B,
        46 => 0x06,
        47 => 0x19,
        48 => 0x05, // Z X C V B
        49 => 0x11,
        50 => 0x10,
        51 => 0x36,
        52 => 0x37,
        53 => 0x38, // N M , . /
        54 => 0xE5,
        55 => 0x55,
        56 => 0xE2,
        57 => 0x2C,
        58 => 0x39,                   // RSHIFT KP* LALT SPACE CAPSLOCK
        59..=68 => (evdev - 1) as u8, // F1..F10 -> 0x3A..0x43
        69 => 0x53,
        70 => 0x47, // NUMLOCK SCROLLLOCK
        71 => 0x5F,
        72 => 0x60,
        73 => 0x61,
        74 => 0x56, // KP7 KP8 KP9 KP-
        75 => 0x5C,
        76 => 0x5D,
        77 => 0x5E,
        78 => 0x57, // KP4 KP5 KP6 KP+
        79 => 0x59,
        80 => 0x5A,
        81 => 0x5B,
        82 => 0x62,
        83 => 0x63, // KP1..KP3 KP0 KP.
        87 => 0x44,
        88 => 0x45, // F11 F12
        96 => 0x58,
        97 => 0xE4,
        98 => 0x54,
        99 => 0x46,
        100 => 0xE6, // KPENTER RCTRL KP/ SYSRQ RALT
        102 => 0x4A,
        103 => 0x52,
        104 => 0x4B, // HOME UP PAGEUP
        105 => 0x50,
        106 => 0x4F, // LEFT RIGHT
        107 => 0x4D,
        108 => 0x51,
        109 => 0x4E, // END DOWN PAGEDOWN
        110 => 0x49,
        111 => 0x4C, // INSERT DELETE
        125 => 0xE3,
        126 => 0xE7,
        127 => 0x65, // LMETA RMETA COMPOSE
        _ => return None,
    })
}

pub(crate) enum WindowBackend {
    Virtio {
        gpu: Arc<VirtioPci>,
        keyboard: VirtioInputInjector,
        tablet: VirtioInputInjector,
    },
    NativeGpu,
}

pub(crate) struct BootWindowHandles {
    pub(crate) backend: WindowBackend,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

fn close_callback(
    control: Arc<MachineControlHandle>,
    escape_requested: Arc<AtomicBool>,
) -> impl FnMut() + Send {
    let mut power_requested = false;
    move || {
        if control.stop_reason().is_some() {
            return;
        }
        if !power_requested {
            power_requested = true;
            match control.shutdown_acpi() {
                Ok(()) => return,
                Err(e) => eprintln!("[fyrun] ACPI power button failed: {}", e.message),
            }
        }
        // Use the RPC shutdown path so stdio publishes stopped/shutdown
        // and the joined machine can commit firmware variables.
        if let Err(e) = control.shutdown_force() {
            eprintln!("[fyrun] shutdown failed: {}", e.message);
            escape_requested.store(true, Ordering::Release);
        }
    }
}

/// Spawns the native display window; 1st close triggers ACPI power button, 2nd forces stop.
pub(crate) fn spawn_boot_window(
    title: String,
    handles: &BootWindowHandles,
    agent_cursor: Arc<Mutex<AgentCursorState>>,
    stop: Arc<AtomicBool>,
    escape_requested: Arc<AtomicBool>,
    control: Arc<MachineControlHandle>,
    native: (&WindowArgs, Arc<ControlEventHub>),
) -> Result<WindowThread, VmmError> {
    let (args, events) = native;
    let (frame_source, input_sink): (Arc<dyn WindowFrameSource>, Arc<dyn WindowInputSink>) =
        match &handles.backend {
            WindowBackend::Virtio {
                gpu,
                keyboard,
                tablet,
            } => (
                Arc::new(GpuFrameSource {
                    gpu: Arc::clone(gpu),
                }),
                Arc::new(VirtioWindowInputSink {
                    keyboard: keyboard.clone(),
                    tablet: tablet.clone(),
                }),
            ),
            WindowBackend::NativeGpu => (
                Arc::new(NativeGpuFrameSource {
                    control: Arc::clone(&control),
                }),
                Arc::new(XhciWindowInputSink {
                    control: Arc::clone(&control),
                    last_pointer: Mutex::new((16384, 16384, 0)),
                }),
            ),
        };
    let config = WindowConfig {
        title,
        initial_width: handles.width,
        initial_height: handles.height,
        frame_source,
        input_sink,
        agent_cursor,
        stop,
        on_close: Box::new(close_callback(control, escape_requested)),
    };
    let window_gen = Arc::new(AtomicU64::new(0));
    let options = args.options_with_gen(Arc::clone(&events), Arc::clone(&window_gen));
    WindowThread::spawn_with_observer(
        config,
        options,
        Box::new(move |ev| {
            window_gen.store(ev.window_gen, Ordering::Release);
            if !events.publish_window_state(DisplayWindowStateEvent {
                window_gen: ev.window_gen,
                window_created: ev.window_created,
                fullscreen: ev.fullscreen,
                hwnd: ev.hwnd,
            }) {
                eprintln!("[fyrun] rejected window state event");
            }
        }),
    )
}

impl WindowArgs {
    #[cfg(test)]
    pub fn options(&self, events: Arc<ControlEventHub>) -> WindowNativeOptions {
        self.options_with_gen(events, Arc::new(AtomicU64::new(0)))
    }

    pub(crate) fn options_with_gen(
        &self,
        events: Arc<ControlEventHub>,
        window_gen: Arc<AtomicU64>,
    ) -> WindowNativeOptions {
        let frames = events.clone();
        let mut opts = WindowNativeOptions {
            native_fullscreen: self.fullscreen,
            exit_hotkey: self.hotkey.clone(),
            ..Default::default()
        };
        opts.on_first_frame = Some(Box::new(move |f| {
            let generation = window_gen.load(Ordering::Acquire);
            let ev = DisplayFirstFrameEvent {
                width: f.width,
                height: f.height,
                frame_count: f.frame_count,
                window_created: f.window_created,
                fullscreen_presented: f.fullscreen_presented,
            };
            let ok = if generation > 0 {
                frames.publish_first_frame_for_gen(generation, ev)
            } else {
                frames.publish_first_frame(ev)
            };
            if !ok {
                eprintln!("[fyrun] rejected first frame event");
            }
        }));
        opts.on_exit_hotkey = Some(Box::new(move |hotkey| {
            if !events.publish_hotkey("native_exit_menu", hotkey) {
                eprintln!("[fyrun] rejected exit hotkey event");
            }
        }));
        opts
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fyrun_control::protocol::ControlEvent;
    use fyrun_host::window::FirstFrameInfo;

    #[cfg(all(windows, target_arch = "x86_64"))]
    #[test]
    fn window_close_then_force_reports_shutdown_to_stdio() -> Result<(), Box<dyn std::error::Error>>
    {
        use fyrun_host::ipc::StdioTransport;
        use fyrun_machine_x86::{BootMedia, ControlServer, Machine, Topology, X86GuestProfile};
        use std::io;
        let t = Topology::for_profile(X86GuestProfile::MacOsQ35, 1, 32 << 20, None)?;
        let media = BootMedia::firmware(vec![0xff; 4096], Some(vec![0xff; 4096]));
        let machine = Machine::boot_native(t, &media, Default::default())?;
        let handle = Arc::new(MachineControlHandle::new(machine));
        let (input, _writer) = io::pipe()?;
        let (reader, output) = io::pipe()?;
        let stream = StdioTransport::from_pipes(input, output)?;
        let mut server = ControlServer::start_stdio_with(handle.clone(), stream)?;
        let escape = Arc::new(AtomicBool::new(false));
        let mut close = close_callback(handle.clone(), escape.clone());
        close();
        assert_eq!(handle.stop_reason(), None);
        close();
        assert_eq!(handle.stop_reason(), Some("shutdown"));
        assert!(!escape.load(Ordering::Acquire));
        server.stop()?;
        let events = io::read_to_string(reader)?;
        let stopped = fyrun_control::protocol::format_stopped_event("shutdown");
        assert_eq!(events.lines().last(), Some(stopped.as_str()));
        drop(close);
        let machine = Arc::into_inner(handle)
            .ok_or("control still retained")?
            .into_machine()?;
        let mut status = [0; 2];
        assert_eq!(
            machine.bus().io_read(0x600, &mut status),
            fyrun_types::BusAccessResult::Handled
        );
        assert_ne!(u16::from_le_bytes(status) & 0x100, 0);
        machine.close()?;
        Ok(())
    }

    #[test]
    fn callbacks_publish_to_independent_rpc_cursors() -> Result<(), String> {
        let events = Arc::new(ControlEventHub::new());
        let mut args = WindowArgs {
            fullscreen: true,
            ..Default::default()
        };
        args.set_hotkey("Ctrl+Shift+F")?;
        let mut opts = args.options(events.clone());
        assert!(opts.native_fullscreen);
        let chord = opts
            .exit_hotkey
            .as_ref()
            .ok_or("missing chord")?
            .canonical();
        opts.on_first_frame
            .as_mut()
            .ok_or("missing frame callback")?(FirstFrameInfo {
            width: 800,
            height: 600,
            frame_count: 1,
            window_created: true,
            fullscreen_presented: true,
        });
        opts.on_exit_hotkey.as_mut().ok_or("missing key callback")?(chord);
        let (batch, cursor) = events.events_since(0);
        assert!(matches!(batch.as_slice(), [
            ControlEvent::DisplayFirstFrame(frame), ControlEvent::InputHotkey(key)
        ] if frame.width == 800 && frame.height == 600 && frame.fullscreen_presented
            && key.action == "native_exit_menu" && key.hotkey == "Ctrl+Shift+F"));
        assert_eq!(events.events_since(0).0, batch);
        assert!(events.events_since(cursor).0.is_empty());
        Ok(())
    }

    #[test]
    fn evdev_to_hid_covers_letters_modifiers_and_navigation() {
        assert_eq!(evdev_to_hid_usage(30), Some(0x04)); // A
        assert_eq!(evdev_to_hid_usage(44), Some(0x1D)); // Z
        assert_eq!(evdev_to_hid_usage(2), Some(0x1E)); // 1
        assert_eq!(evdev_to_hid_usage(11), Some(0x27)); // 0
        assert_eq!(evdev_to_hid_usage(28), Some(0x28)); // Enter
        assert_eq!(evdev_to_hid_usage(57), Some(0x2C)); // Space
        assert_eq!(evdev_to_hid_usage(125), Some(0xE3)); // Left Meta (Cmd)
        assert_eq!(evdev_to_hid_usage(42), Some(0xE1)); // Left Shift
        assert_eq!(evdev_to_hid_usage(103), Some(0x52)); // Up arrow
        assert_eq!(evdev_to_hid_usage(999), None);
    }
}
