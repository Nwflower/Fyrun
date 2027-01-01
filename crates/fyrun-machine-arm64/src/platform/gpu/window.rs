//! ARM64 display 0. Native callbacks can arrive before the machine or its control server exists.
mod input;

use crate::platform::{
    Arm64ControlHandler, Arm64Machine,
    gpu_abi::*,
    gpu_dylib::{Result, device},
};
use fyrun_control::protocol::{
    CAP_DISPLAY_FIRST_FRAME, CAP_DISPLAY_WINDOW_STATE, CAP_INPUT_HOTKEY, ControlError,
    ControlEvent, ControlEventHub, ControlHandler, DisplayFirstFrameEvent, DisplayInfoSnapshot,
    DisplayWindowState, DisplayWindowStateEvent, PortForwardInfo, StatusSnapshot, VmInfoSnapshot,
};
use fyrun_gpu_native::{
    dylib::{SetHooks, Window},
    guarded,
    stream::status,
};
use fyrun_gpu_reims::ReimsGpuBackend;
use fyrun_host::window::ExitHotkeySpec;
use fyrun_types::VmmError;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard, Weak},
};

#[derive(Default)]
struct State {
    input: Option<Arc<input::WindowInput>>,
    closed: bool,
    shutdown: bool,
    cookie: Option<usize>,
    hooks_registered: bool,
    deferred_fullscreen: Option<Weak<dyn ReimsGpuBackend>>,
    generation: u64,
    created: bool,
    fullscreen: bool,
    hwnd: Option<u64>,
    frame: Option<(u32, u32)>,
}

impl State {
    fn next_generation(&mut self) {
        self.generation = self.generation.saturating_add(1);
        self.frame = None;
    }

    fn stop(mut state: MutexGuard<'_, Self>) {
        state.shutdown = true;
        let input = state.input.clone();
        drop(state);
        if let Some(input) = input {
            input.wake.request_stop();
        }
    }
}

pub struct NativeWindow {
    events: ControlEventHub,
    state: Mutex<State>,
    fullscreen: bool,
    hotkey: Option<ExitHotkeySpec>,
    managed: bool,
    title: Option<String>,
    #[cfg(test)]
    applied_titles: Mutex<Vec<(u64, String)>>,
}

impl NativeWindow {
    pub fn new(fullscreen: bool, hotkey: Option<ExitHotkeySpec>, managed: bool) -> Arc<Self> {
        Self::with_title(fullscreen, hotkey, managed, None)
    }

    pub fn with_title(
        fullscreen: bool,
        hotkey: Option<ExitHotkeySpec>,
        managed: bool,
        title: Option<String>,
    ) -> Arc<Self> {
        Arc::new(Self {
            events: ControlEventHub::new(),
            state: Mutex::default(),
            fullscreen,
            hotkey,
            managed,
            title,
            #[cfg(test)]
            applied_titles: Mutex::default(),
        })
    }

    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    fn apply_title(&self, hwnd: u64, title: &str) {
        #[cfg(test)]
        {
            self.applied_titles
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((hwnd, title.to_owned()));
        }
        fyrun_host::window::set_window_title(hwnd, title);
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn attach_machine(&self, machine: &Arc<Arm64Machine>) {
        let input = Arc::new(input::WindowInput::new(machine));
        let mut state = self.lock();
        state.input = Some(input);
        let shutdown = state.shutdown;
        drop(state);
        if shutdown {
            machine.wake().request_stop();
        }
    }

    /// Called after the whole machine restore commits. The producer has bound
    /// display 0 by then. Never reenter the device from a window callback.
    pub fn after_restore(&self) -> Result<()> {
        let pending = self.lock().deferred_fullscreen.take();
        if let Some(weak) = pending {
            let gpu = weak
                .upgrade()
                .ok_or_else(|| device("GPU released during restore"))?;
            gpu.set_native_fullscreen(0, true)?;
        }
        Ok(())
    }

    pub(in crate::platform) fn boot_closed(&self) {
        State::stop(self.lock());
    }

    pub fn shutdown_requested(&self) -> bool {
        self.lock().shutdown
    }

    fn publish(&self, s: &State) {
        if !self.events.publish_window_state(DisplayWindowStateEvent {
            window_gen: s.generation,
            window_created: s.created,
            fullscreen: s.fullscreen,
            hwnd: s.hwnd,
        }) {
            eprintln!("ARM64 window state event rejected");
        }
    }

    /// Preserve all existing ARM64 control operations while adding the native event stream.
    pub fn control(self: &Arc<Self>, inner: Arc<Arm64ControlHandler>) -> Arc<dyn ControlHandler> {
        Arc::new(WindowControl {
            inner,
            window: self.clone(),
        })
    }
}

// Reuse the graphics registration's never-recycled opaque cookie. Release need not
// join a close callback. Clone under the lock and never dereference a foreign ctx.
static WINDOWS: Mutex<BTreeMap<usize, Arc<NativeWindow>>> = Mutex::new(BTreeMap::new());
pub(in crate::platform) struct WindowRegistration(usize, Arc<NativeWindow>);

impl Drop for WindowRegistration {
    fn drop(&mut self) {
        WINDOWS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}

impl WindowRegistration {
    pub fn new(
        window: Arc<NativeWindow>,
        ctx: Handle,
        modes: &[RvgDisplayCoord],
        api: &RvgNativeExtensions,
    ) -> Result<Self> {
        if modes.len() != 1 {
            return Err(device("native ARM64 window requires one display"));
        }
        if window.fullscreen && api.set_fullscreen.is_none() {
            return Err(VmmError::Unsupported("native fullscreen control"));
        }
        if window.hotkey.is_some()
            && (api.set_exit_hotkey.is_none() || api.set_native_hooks.is_none())
        {
            return Err(VmmError::Unsupported("native exit hotkey and hooks"));
        }
        let mut windows = WINDOWS
            .lock()
            .map_err(|_| device("window registry poisoned"))?;
        {
            let mut s = window.lock();
            if s.generation != 0 {
                return Err(device("native window already bound"));
            }
            s.cookie = Some(ctx.addr());
            s.next_generation();
        }
        windows.insert(ctx.addr(), window.clone());
        Ok(Self(ctx.addr(), window))
    }
}

impl Window for WindowRegistration {
    fn callbacks(&self) -> RvgWindowCallbacks {
        RvgWindowCallbacks {
            struct_size: size_of::<RvgWindowCallbacks>() as u32,
            ctx: std::ptr::without_provenance_mut(self.0),
            pointer: Some(input::pointer),
            key: Some(input::key),
            close: Some(close),
            scroll: Some(input::scroll),
            resume: Some(input::resume),
        }
    }

    /// # Safety
    /// h belongs to gpu, with matching live native-window exports and this registration.
    unsafe fn install(
        &self,
        gpu: &Arc<dyn ReimsGpuBackend>,
        h: Handle,
        set: Option<SetHooks>,
        loads_snapshot: bool,
    ) -> Result<()> {
        if let Some(set) = set {
            let hooks = RvgNativeWindowHooks {
                struct_size: size_of::<RvgNativeWindowHooks>() as u32,
                ctx: std::ptr::without_provenance_mut(self.0),
                window_created: Some(created),
                fullscreen_changed: Some(fullscreen),
                first_frame: Some(first_frame),
                exit_hotkey: Some(exit_hotkey),
            };
            // SAFETY: The export copies this sized table synchronously. The device
            // owns the cookie until release. Registration may call back immediately.
            status(unsafe { set(h, &hooks) }, &[])?;
            self.1.lock().hooks_registered = true;
        }
        // The device already owns this registration. Any error below drops
        // it through the same unregister-before-release path as normal teardown.
        if self.1.fullscreen {
            if loads_snapshot {
                self.1.lock().deferred_fullscreen = Some(Arc::downgrade(gpu));
            } else {
                gpu.set_native_fullscreen(0, true)?;
            }
        }
        if let Some(chord) = &self.1.hotkey {
            gpu.set_exit_hotkey(chord.canonical())?;
        }
        Ok(())
    }

    /// # Safety
    /// Final owner of h, paired with install's exports, before native release.
    unsafe fn unregister(&self, h: Handle, set: Option<SetHooks>) {
        let registered = {
            let mut state = self.1.lock();
            state.cookie = None;
            state.deferred_fullscreen = None;
            std::mem::take(&mut state.hooks_registered)
        };
        if registered && let Some(set) = set {
            // SAFETY: NULL removes this device's copied table. No locks held
            // while the producer synchronizes with in-flight callbacks.
            if let Err(e) = status(unsafe { set(h, std::ptr::null()) }, &[]) {
                eprintln!("ARM64 window hook removal failed: {e}");
            }
        }
    }

    fn reset(&self) {
        let mut s = self.1.lock();
        if s.hooks_registered && !s.closed {
            s.next_generation();
            self.1.publish(&s);
        }
    }
}

fn dispatch(ctx: Handle, display: u32, f: impl FnOnce(&NativeWindow, MutexGuard<'_, State>)) {
    if display != 0 {
        return;
    }
    guarded((), || {
        let window = WINDOWS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&ctx.addr())
            .cloned();
        if let Some(window) = window {
            let state = window.lock();
            if state.cookie == Some(ctx.addr()) && !state.closed {
                f(&window, state);
            }
        }
    })
}

extern "C" fn created(ctx: Handle, display: u32, kind: u32, handle: Handle) {
    dispatch(ctx, display, |w, mut s| {
        if s.created {
            s.next_generation();
            s.fullscreen = false;
        }
        s.created = true;
        let hwnd = (kind == 1 && !handle.is_null()).then_some(handle.addr() as u64);
        s.hwnd = hwnd;
        w.publish(&s);
        drop(s);
        if let (Some(raw), Some(title)) = (hwnd, w.title.as_deref()) {
            w.apply_title(raw, title);
        }
    })
}
extern "C" fn fullscreen(ctx: Handle, display: u32, enabled: u8) {
    dispatch(ctx, display, |w, mut s| {
        s.fullscreen = enabled != 0;
        w.publish(&s);
    })
}
extern "C" fn first_frame(ctx: Handle, display: u32, width: u32, height: u32) {
    dispatch(ctx, display, |w, mut s| {
        if w.events.publish_first_frame_for_gen(
            s.generation,
            DisplayFirstFrameEvent {
                width,
                height,
                frame_count: 1,
                window_created: s.created,
                fullscreen_presented: s.fullscreen,
            },
        ) {
            s.frame = Some((width, height));
        }
    })
}
extern "C" fn exit_hotkey(ctx: Handle, display: u32) {
    dispatch(ctx, display, |w, s| {
        if let Some(chord) = &w.hotkey
            && (!w
                .events
                .publish_hotkey("native_exit_menu", chord.canonical())
                || !w.managed)
        {
            State::stop(s);
        }
    })
}
extern "C" fn close(ctx: Handle) {
    dispatch(ctx, 0, |w, mut s| {
        s.closed = true;
        s.created = false;
        s.fullscreen = false;
        s.hwnd = None;
        s.frame = None;
        w.publish(&s);
        State::stop(s);
    })
}

struct WindowControl {
    inner: Arc<Arm64ControlHandler>,
    window: Arc<NativeWindow>,
}

type Rpc<T> = std::result::Result<T, ControlError>;

impl ControlHandler for WindowControl {
    fn capabilities(&self) -> Vec<String> {
        let mut caps = self.inner.capabilities();
        if self.window.lock().hooks_registered {
            caps.extend([
                CAP_DISPLAY_WINDOW_STATE.into(),
                CAP_DISPLAY_FIRST_FRAME.into(),
            ]);
            if self.window.hotkey.is_some() {
                caps.push(CAP_INPUT_HOTKEY.into());
            }
        }
        caps
    }

    fn events_since(&self, cursor: u64) -> (Vec<ControlEvent>, u64) {
        self.window.events.events_since(cursor)
    }
    fn display_window_state(&self) -> Option<DisplayWindowState> {
        self.display_window_snapshot().map(|(state, _)| state)
    }
    fn display_window_snapshot(&self) -> Option<(DisplayWindowState, Option<u64>)> {
        let s = self.window.lock();
        s.hooks_registered.then_some((
            DisplayWindowState {
                window_created: s.created,
                fullscreen: s.fullscreen,
                hwnd: s.hwnd,
            },
            Some(s.generation),
        ))
    }
    fn display_window_gen(&self) -> Option<u64> {
        let s = self.window.lock();
        s.hooks_registered.then_some(s.generation)
    }
    fn display_info(&self) -> Option<DisplayInfoSnapshot> {
        if let Some((width, height)) = self.window.lock().frame {
            return Some(DisplayInfoSnapshot {
                width,
                height,
                active: true,
                frame_count: 1,
            });
        }
        self.inner.display_info()
    }
    fn stop_reason(&self) -> Option<&'static str> {
        self.inner
            .stop_reason()
            .or_else(|| self.window.shutdown_requested().then_some("shutdown"))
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
    fn shutdown_acpi(&self) -> Rpc<()> {
        self.inner.shutdown_acpi()
    }
    fn shutdown_force(&self) -> Rpc<()> {
        self.inner.shutdown_force()
    }
    fn reboot(&self) -> Rpc<()> {
        self.inner.reboot()
    }
    fn serial_write(&self, data: &[u8]) -> Rpc<()> {
        self.inner.serial_write(data)
    }
    fn vm_pause(&self) -> Rpc<()> {
        self.inner.vm_pause()
    }
    fn vm_resume(&self) -> Rpc<()> {
        self.inner.vm_resume()
    }
    fn vm_snapshot_save(&self, path: &str) -> Rpc<u64> {
        self.inner.vm_snapshot_save(path)
    }
    fn display_screenshot(&self, path: &str) -> Rpc<usize> {
        self.inner.display_screenshot(path)
    }
    fn input_key(&self, code: u16, pressed: bool) -> Rpc<()> {
        self.inner.input_key(code, pressed)
    }
    fn input_pointer(&self, x: u32, y: u32, buttons: u8, scroll: i32) -> Rpc<()> {
        self.inner.input_pointer(x, y, buttons, scroll)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_window_applies_title_once_per_creation_without_fighting_later_events() {
        let cookie = 0x55aa_0001usize;
        let ctx = std::ptr::without_provenance_mut(cookie);
        let window = NativeWindow::with_title(false, None, true, Some("Reims macOS 1".into()));
        assert_eq!(window.title(), Some("Reims macOS 1"));
        {
            let mut s = window.lock();
            s.cookie = Some(cookie);
            s.next_generation();
        }
        WINDOWS.lock().unwrap().insert(cookie, window.clone());
        let _reg = WindowRegistration(cookie, window.clone());

        created(ctx, 0, 1, std::ptr::without_provenance_mut(0x1234));
        fullscreen(ctx, 0, 1);
        first_frame(ctx, 0, 1280, 720);
        fullscreen(ctx, 0, 0);
        assert_eq!(
            *window.applied_titles.lock().unwrap(),
            vec![(0x1234, "Reims macOS 1".to_owned())]
        );
    }
}
