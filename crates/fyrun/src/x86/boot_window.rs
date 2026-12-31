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

pub(crate) struct BootWindowHandles {
    pub(crate) gpu: Arc<VirtioPci>,
    pub(crate) keyboard: VirtioInputInjector,
    pub(crate) tablet: VirtioInputInjector,
    pub(crate) width: u32,
    pub(crate) height: u32,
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
    let mut close_count = 0u8;
    let config = WindowConfig {
        title,
        initial_width: handles.width,
        initial_height: handles.height,
        frame_source: Arc::new(GpuFrameSource {
            gpu: Arc::clone(&handles.gpu),
        }),
        input_sink: Arc::new(VirtioWindowInputSink {
            keyboard: handles.keyboard.clone(),
            tablet: handles.tablet.clone(),
        }),
        agent_cursor,
        stop,
        on_close: Box::new(move || {
            close_count = close_count.saturating_add(1);
            if close_count == 1 {
                if let Err(e) = control.shutdown_acpi() {
                    eprintln!("[fyrun] ACPI power button failed: {}", e.message);
                }
            } else {
                escape_requested.store(true, Ordering::Release);
            }
        }),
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
}
