//! Native `reims_vgpu` GPU window bridge for x86 Q35 machines.
//!
//! Callbacks run on `reims-vgpu.ui` and must never block on VM locks; all input
//! and close actions are forwarded through a bounded non-blocking worker queue.
use crate::control::MachineControlHandle;
use crate::{Result, device, gpu_abi::*};
use fyrun_control::protocol::{
    CAP_DISPLAY_FIRST_FRAME, CAP_DISPLAY_WINDOW_STATE, CAP_INPUT_HOTKEY, ControlEvent,
    ControlEventHub, ControlHandler, DisplayFirstFrameEvent, DisplayInfoSnapshot,
    DisplayWindowState, DisplayWindowStateEvent,
};
use fyrun_gpu_native::{
    dylib::{SetHooks, Window},
    guarded,
    stream::status,
};
use fyrun_gpu_reims::ReimsGpuBackend;
use fyrun_host::window::{
    AgentCursorState, AsyncInputQueue, ExitHotkeySpec, UiInputEvent, scale_client_to_tablet,
    set_window_title,
};
use fyrun_types::VmmError;
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Instant,
};

#[derive(Default)]
struct State {
    cookie: Option<usize>,
    hooks_registered: bool,
    deferred_fullscreen: Option<Weak<dyn ReimsGpuBackend>>,
    generation: u64,
    created: bool,
    fullscreen: bool,
    hwnd: Option<u64>,
    frame: Option<(u32, u32)>,
    last_buttons: u8,
    closed: bool,
    worker: Option<JoinHandle<()>>,
    close_pending: bool,
}

impl State {
    fn next_generation(&mut self) {
        self.generation = self.generation.saturating_add(1);
        self.frame = None;
    }
}

/// Coordinates `reims_vgpu` native GPU window lifecycle, hooks, and non-blocking xHCI input.
pub struct X86NativeWindow {
    title: String,
    fullscreen: bool,
    hotkey: Option<ExitHotkeySpec>,
    managed: bool,
    events: ControlEventHub,
    input: Arc<AsyncInputQueue>,
    agent_cursor: Arc<Mutex<AgentCursorState>>,
    close_flag: AtomicBool,
    /// The library closes a window only once the person chose to cut the power.
    turn_off: AtomicBool,
    state: Mutex<State>,
}

impl X86NativeWindow {
    pub fn new(
        title: String,
        fullscreen: bool,
        hotkey: Option<ExitHotkeySpec>,
        managed: bool,
        agent_cursor: Arc<Mutex<AgentCursorState>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            title,
            fullscreen,
            hotkey,
            managed,
            events: ControlEventHub::new(),
            input: Arc::new(AsyncInputQueue::new()),
            agent_cursor,
            close_flag: AtomicBool::new(false),
            turn_off: AtomicBool::new(false),
            state: Mutex::default(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Starts the dedicated input/close forwarding thread bound to `control`.
    pub fn attach(
        self: &Arc<Self>,
        control: Arc<MachineControlHandle>,
        escape: Arc<AtomicBool>,
    ) -> Result<()> {
        let mut s = self.lock();
        if s.worker.is_some() {
            return Ok(());
        }
        let close_now = s.close_pending;
        s.close_pending = false;
        let window = Arc::clone(self);
        let handle = thread::Builder::new()
            .name("fyrun-x86-win-input".into())
            .spawn(move || run_input_worker(window, control, escape, close_now))
            .map_err(|e| device(format!("spawn native window input worker: {e}")))?;
        s.worker = Some(handle);
        Ok(())
    }

    /// Stops and joins the input forwarding worker thread.
    pub fn finish(&self) {
        self.input.close();
        let worker = self.lock().worker.take();
        if let Some(handle) = worker {
            let _ = handle.join();
        }
    }

    /// Applies deferred fullscreen after a snapshot restore commits.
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

    pub fn capabilities(&self) -> Vec<String> {
        let mut caps = Vec::new();
        if self.lock().hooks_registered {
            caps.push(CAP_DISPLAY_WINDOW_STATE.into());
            caps.push(CAP_DISPLAY_FIRST_FRAME.into());
            if self.hotkey.is_some() {
                caps.push(CAP_INPUT_HOTKEY.into());
            }
        }
        caps
    }

    pub fn events_since(&self, cursor: u64) -> (Vec<ControlEvent>, u64) {
        self.events.events_since(cursor)
    }

    pub fn snapshot(&self) -> Option<(DisplayWindowState, Option<u64>)> {
        let s = self.lock();
        s.hooks_registered.then_some((
            DisplayWindowState {
                window_created: s.created,
                fullscreen: s.fullscreen,
                hwnd: s.hwnd,
            },
            (s.generation > 0).then_some(s.generation),
        ))
    }

    pub fn display_info(&self) -> Option<DisplayInfoSnapshot> {
        self.lock()
            .frame
            .map(|(width, height)| DisplayInfoSnapshot {
                width,
                height,
                active: true,
                frame_count: 1,
            })
    }

    fn publish(&self, s: &State) {
        if !self.events.publish_window_state(DisplayWindowStateEvent {
            window_gen: s.generation,
            window_created: s.created,
            fullscreen: s.fullscreen,
            hwnd: s.hwnd,
        }) {
            eprintln!("[fyrun] x86 native window state event rejected");
        }
    }

    fn request_close(&self, s: &mut State) {
        self.close_flag.store(true, Ordering::Release);
        if s.worker.is_none() {
            s.close_pending = true;
        }
        // Wake the input worker if it is sleeping on the queue.
        self.input.push(UiInputEvent::Scroll(0));
    }
}

fn dispatch_close(
    window: &X86NativeWindow,
    control: &MachineControlHandle,
    escape: &AtomicBool,
    power_requested: &mut bool,
) {
    if control.stop_reason().is_some() {
        return;
    }
    if !window.turn_off.load(Ordering::Acquire) && !*power_requested {
        *power_requested = true;
        match control.shutdown_acpi() {
            Ok(()) => return,
            Err(e) => eprintln!("[fyrun] ACPI power button failed: {}", e.message),
        }
    }
    if let Err(e) = control.shutdown_force() {
        eprintln!("[fyrun] shutdown failed: {}", e.message);
        escape.store(true, Ordering::Release);
    }
}

fn run_input_worker(
    window: Arc<X86NativeWindow>,
    control: Arc<MachineControlHandle>,
    escape: Arc<AtomicBool>,
    initial_close: bool,
) {
    let mut last_pointer = (16384u32, 16384u32, 0u8);
    let mut power_requested = false;
    if initial_close {
        dispatch_close(&window, &control, &escape, &mut power_requested);
    }
    while let Some(ev) = window.input.pop_blocking() {
        if window.close_flag.swap(false, Ordering::AcqRel) {
            dispatch_close(&window, &control, &escape, &mut power_requested);
        }
        match ev {
            UiInputEvent::Pointer { x, y, buttons } | UiInputEvent::Button { x, y, buttons } => {
                last_pointer = (x, y, buttons);
                let _ = control.input_pointer(x, y, buttons, 0);
            }
            UiInputEvent::Scroll(delta) if delta != 0 => {
                let (x, y, buttons) = last_pointer;
                let _ = control.input_pointer(x, y, buttons, delta);
            }
            UiInputEvent::Scroll(_) => {}
            UiInputEvent::Key { code, pressed } => {
                let _ = control.input_key(code, pressed);
            }
        }
    }
}

static WINDOWS: Mutex<BTreeMap<usize, Arc<X86NativeWindow>>> = Mutex::new(BTreeMap::new());
pub(crate) struct X86WindowRegistration(usize, Arc<X86NativeWindow>);

impl Drop for X86WindowRegistration {
    fn drop(&mut self) {
        WINDOWS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}

impl X86WindowRegistration {
    pub fn new(
        window: Arc<X86NativeWindow>,
        ctx: Handle,
        modes: &[RvgDisplayCoord],
        api: &RvgNativeExtensions,
    ) -> Result<Self> {
        if modes.len() != 1 {
            return Err(device("native x86 window requires one display"));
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
            .map_err(|_| device("x86 window registry poisoned"))?;
        {
            let mut s = window.lock();
            if s.generation != 0 {
                return Err(device("x86 native window already bound"));
            }
            s.cookie = Some(ctx.addr());
            s.next_generation();
        }
        windows.insert(ctx.addr(), window.clone());
        Ok(Self(ctx.addr(), window))
    }
}

impl Window for X86WindowRegistration {
    fn callbacks(&self) -> RvgWindowCallbacks {
        RvgWindowCallbacks {
            struct_size: size_of::<RvgWindowCallbacks>() as u32,
            ctx: std::ptr::without_provenance_mut(self.0),
            pointer: Some(on_pointer),
            key: Some(on_key),
            close: Some(on_close),
            scroll: Some(on_scroll),
            resume: None,
        }
    }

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
                window_created: Some(on_created),
                fullscreen_changed: Some(on_fullscreen),
                first_frame: Some(on_first_frame),
                exit_hotkey: Some(on_exit_hotkey),
            };
            // SAFETY: Export copies this sized table synchronously. Cookie lives until release.
            status(unsafe { set(h, &hooks) }, &[])?;
            self.1.lock().hooks_registered = true;
        }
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

    unsafe fn unregister(&self, h: Handle, set: Option<SetHooks>) {
        let registered = {
            let mut s = self.1.lock();
            s.cookie = None;
            s.deferred_fullscreen = None;
            std::mem::take(&mut s.hooks_registered)
        };
        if registered && let Some(set) = set {
            // SAFETY: NULL removes this device's copied hook table synchronously.
            if let Err(e) = status(unsafe { set(h, std::ptr::null()) }, &[]) {
                eprintln!("[fyrun] x86 window hook removal failed: {e}");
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

fn lookup(ctx: Handle) -> Option<Arc<X86NativeWindow>> {
    WINDOWS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&ctx.addr())
        .cloned()
}

fn dispatch_hook(ctx: Handle, display: u32, f: impl FnOnce(&X86NativeWindow, &mut State)) {
    if display != 0 {
        return;
    }
    guarded((), || {
        if let Some(window) = lookup(ctx) {
            let mut s = window.lock();
            if s.cookie == Some(ctx.addr()) && !s.closed {
                f(&window, &mut s);
            }
        }
    })
}

unsafe extern "C" fn on_pointer(
    ctx: Handle,
    x: u16,
    y: u16,
    width: u16,
    height: u16,
    buttons: u32,
) {
    guarded((), || {
        let Some(window) = lookup(ctx) else { return };
        let (tx, ty) = scale_client_to_tablet(
            i32::from(x),
            i32::from(y),
            i32::from(width.max(1)),
            i32::from(height.max(1)),
        );
        let mask = (buttons & 0x07) as u8;
        let now = Instant::now();
        let button_changed = {
            let mut s = window.lock();
            let changed = s.last_buttons != mask;
            s.last_buttons = mask;
            changed
        };
        if button_changed {
            if mask != 0
                && let Ok(mut cursor) = window.agent_cursor.try_lock()
            {
                cursor.record_user_action_if_newer(now);
            }
            window.input.push(UiInputEvent::Button {
                x: tx,
                y: ty,
                buttons: mask,
            });
        } else {
            let suppress = window
                .agent_cursor
                .try_lock()
                .map(|c| c.should_suppress_window_hover(true, mask, now))
                .unwrap_or(false);
            if !suppress {
                window.input.push(UiInputEvent::Pointer {
                    x: tx,
                    y: ty,
                    buttons: mask,
                });
            }
        }
    });
}

unsafe extern "C" fn on_key(ctx: Handle, usage: u16, down: bool) {
    guarded((), || {
        let Some(window) = lookup(ctx) else { return };
        if down && let Ok(mut cursor) = window.agent_cursor.try_lock() {
            cursor.record_user_action_if_newer(Instant::now());
        }
        window.input.push(UiInputEvent::Key {
            code: usage,
            pressed: down,
        });
    });
}

unsafe extern "C" fn on_scroll(ctx: Handle, scroll: *const RvgWindowScroll) {
    guarded((), || {
        if scroll.is_null() {
            return;
        }
        let Some(window) = lookup(ctx) else { return };
        // SAFETY: `reims_vgpu` guarantees `scroll` points to a valid `RvgWindowScroll` for this call.
        let notches = unsafe { (*scroll).notches_dy };
        if notches != 0 {
            if let Ok(mut cursor) = window.agent_cursor.try_lock() {
                cursor.record_user_action_if_newer(Instant::now());
            }
            window.input.push(UiInputEvent::Scroll(notches));
        }
    });
}

unsafe extern "C" fn on_close(ctx: Handle) {
    guarded((), || {
        let Some(window) = lookup(ctx) else { return };
        let mut s = window.lock();
        if s.cookie != Some(ctx.addr()) {
            return;
        }
        window.turn_off.store(true, Ordering::Release);
        window.request_close(&mut s);
    });
}

unsafe extern "C" fn on_created(ctx: Handle, display: u32, kind: u32, handle: Handle) {
    dispatch_hook(ctx, display, |w, s| {
        if s.created {
            s.next_generation();
            s.fullscreen = false;
        }
        s.created = true;
        let hwnd = (kind == 1 && !handle.is_null()).then_some(handle.addr() as u64);
        s.hwnd = hwnd;
        if let Some(raw) = hwnd {
            set_window_title(raw, &w.title);
        }
        w.publish(s);
    });
}

unsafe extern "C" fn on_fullscreen(ctx: Handle, display: u32, enabled: u8) {
    dispatch_hook(ctx, display, |w, s| {
        s.fullscreen = enabled != 0;
        w.publish(s);
    });
}

unsafe extern "C" fn on_first_frame(ctx: Handle, display: u32, width: u32, height: u32) {
    dispatch_hook(ctx, display, |w, s| {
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
    });
}

unsafe extern "C" fn on_exit_hotkey(ctx: Handle, display: u32) {
    dispatch_hook(ctx, display, |w, s| {
        if let Some(chord) = &w.hotkey
            && (!w
                .events
                .publish_hotkey("native_exit_menu", chord.canonical())
                || !w.managed)
        {
            w.request_close(s);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bound(cookie: usize) -> (Arc<X86NativeWindow>, X86WindowRegistration) {
        let hotkey = ExitHotkeySpec::parse("ctrl+alt+q").expect("hotkey");
        let window = X86NativeWindow::new(
            "close".into(),
            false,
            Some(hotkey),
            false,
            Arc::new(Mutex::new(AgentCursorState::default())),
        );
        window.lock().cookie = Some(cookie);
        WINDOWS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(cookie, window.clone());
        let registration = X86WindowRegistration(cookie, window.clone());
        (window, registration)
    }

    #[test]
    fn only_a_confirmed_close_cuts_the_power() {
        let (confirmed, _a) = bound(usize::MAX - 1);
        // SAFETY: The callback takes the cookie as an opaque key and never dereferences it.
        unsafe { on_close(std::ptr::without_provenance_mut(usize::MAX - 1)) };
        assert!(confirmed.close_flag.load(Ordering::Acquire));
        assert!(confirmed.turn_off.load(Ordering::Acquire));

        let (hotkey, _b) = bound(usize::MAX - 2);
        // SAFETY: As above.
        unsafe { on_exit_hotkey(std::ptr::without_provenance_mut(usize::MAX - 2), 0) };
        assert!(hotkey.close_flag.load(Ordering::Acquire));
        assert!(!hotkey.turn_off.load(Ordering::Acquire));
    }
}
