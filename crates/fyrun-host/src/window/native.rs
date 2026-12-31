//! Thread-safe publication and UI-thread-only callbacks.
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io;
use std::sync::{
    Arc, Mutex, MutexGuard,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use super::{AsyncInputQueue, ExitHotkeySpec, HotkeyTracker};

static LAST_WINDOW_GEN: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowStateEvent {
    pub window_gen: u64,
    pub window_created: bool,
    pub fullscreen: bool,
    pub hwnd: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WindowPresentationState {
    pub window_created: bool,
    pub fullscreen: bool,
    /// HWND on Windows, XID on X11, absent on Wayland.
    pub hwnd: Option<u64>,
    pub first_frame_presented: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FirstFrameInfo {
    pub width: u32,
    pub height: u32,
    pub frame_count: u64,
    pub window_created: bool,
    pub fullscreen_presented: bool,
}

type ExitCallback = Box<dyn FnMut(&str) + Send>;
type FrameCallback = Box<dyn FnMut(FirstFrameInfo) + Send>;
type StateCallback = Box<dyn FnMut(WindowStateEvent) + Send>;

#[derive(Default)]
pub struct WindowNativeOptions {
    pub native_fullscreen: bool,
    pub exit_hotkey: Option<ExitHotkeySpec>,
    pub on_first_frame: Option<FrameCallback>,
    pub on_exit_hotkey: Option<ExitCallback>,
}

#[derive(Default)]
struct Presentation {
    window_gen: u64,
    snapshot: WindowPresentationState,
}

impl Presentation {
    fn event(&self) -> WindowStateEvent {
        WindowStateEvent {
            window_gen: self.window_gen,
            window_created: self.snapshot.window_created,
            fullscreen: self.snapshot.fullscreen,
            hwnd: self.snapshot.hwnd,
        }
    }
}

pub(super) struct WindowControl {
    state: Mutex<Presentation>,
    pub requested: AtomicBool,
}

impl WindowControl {
    fn state(&self) -> MutexGuard<'_, Presentation> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn snapshot(&self) -> WindowPresentationState {
        self.state().snapshot
    }

    pub fn presentation_snapshot(&self) -> WindowStateEvent {
        self.state().event()
    }
}

struct WindowStateObserver {
    callback: Cell<Option<StateCallback>>,
    pending: RefCell<VecDeque<WindowStateEvent>>,
}

impl WindowStateObserver {
    fn notify(&self, event: WindowStateEvent) {
        // Win32 can dispatch another transition synchronously inside a callback.
        let Some(mut callback) = self.callback.take() else {
            self.pending.borrow_mut().push_back(event);
            return;
        };
        callback(event);
        loop {
            let Some(next) = self.pending.borrow_mut().pop_front() else {
                break;
            };
            callback(next);
        }
        self.callback.set(Some(callback));
    }
}

pub(super) struct NativeWindow {
    pub control: Arc<WindowControl>,
    tracker: RefCell<Option<HotkeyTracker>>,
    pub input: Arc<AsyncInputQueue>,
    on_exit: Cell<Option<ExitCallback>>,
    on_first: Cell<Option<FrameCallback>>,
    observer: Option<WindowStateObserver>,
}

impl NativeWindow {
    pub fn new(options: WindowNativeOptions) -> Self {
        Self {
            control: Arc::new(WindowControl {
                state: Mutex::default(),
                requested: AtomicBool::new(options.native_fullscreen),
            }),
            input: Arc::default(),
            tracker: RefCell::new(options.exit_hotkey.map(HotkeyTracker::new)),
            on_exit: Cell::new(options.on_exit_hotkey),
            on_first: Cell::new(options.on_first_frame),
            observer: None,
        }
    }

    pub fn observe(&mut self, callback: StateCallback) {
        self.observer = Some(WindowStateObserver {
            callback: Cell::new(Some(callback)),
            pending: RefCell::default(),
        });
    }

    pub fn requested(&self) -> bool {
        self.control.requested.load(Ordering::Acquire)
    }

    fn update(&self, change: impl FnOnce(&mut Presentation)) {
        let mut state = self.control.state();
        let before = state.event();
        change(&mut state);
        let after = state.event();
        drop(state);
        if before != after
            && let Some(observer) = &self.observer
        {
            observer.notify(after);
        }
    }

    pub fn created(&self, hwnd: Option<u64>, fullscreen: bool) -> io::Result<()> {
        let previous = LAST_WINDOW_GEN
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| io::Error::other("native window generation exhausted"))?;
        self.update(|state| {
            state.window_gen = previous + 1;
            state.snapshot = WindowPresentationState {
                window_created: true,
                hwnd,
                fullscreen,
                first_frame_presented: false,
            };
        });
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub fn remapped(&self, xid: u64, fullscreen: bool) {
        self.update(|state| {
            state.snapshot.window_created = true;
            state.snapshot.hwnd = Some(xid);
            state.snapshot.fullscreen = fullscreen;
        });
    }

    pub fn destroyed(&self) {
        self.update(|state| {
            state.snapshot.window_created = false;
            state.snapshot.hwnd = None;
            state.snapshot.fullscreen = false;
        });
    }

    pub fn fullscreen(&self, enabled: bool) {
        self.update(|state| {
            state.snapshot.fullscreen = state.snapshot.window_created && enabled;
        });
    }

    pub fn presented(&self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        let fullscreen_presented = {
            let state = &mut self.control.state().snapshot;
            if !state.window_created || state.first_frame_presented {
                return;
            }
            state.first_frame_presented = true;
            state.fullscreen
        };
        if let Some(mut callback) = self.on_first.take() {
            callback(FirstFrameInfo {
                width,
                height,
                frame_count: 1,
                window_created: true,
                fullscreen_presented,
            });
            self.on_first.set(Some(callback));
        }
    }

    pub fn intercept(&self, code: u16, pressed: bool) -> bool {
        let (swallow, trigger) = self
            .tracker
            .borrow_mut()
            .as_mut()
            .map_or((false, None), |tracker| tracker.intercept(code, pressed));
        if let Some(name) = trigger
            && let Some(mut callback) = self.on_exit.take()
        {
            callback(&name);
            self.on_exit.set(Some(callback));
        }
        swallow
    }

    #[cfg(target_os = "linux")]
    pub fn has_hotkey(&self) -> bool {
        self.tracker.borrow().is_some()
    }

    pub fn reset_hotkey(&self) {
        if let Some(tracker) = self.tracker.borrow_mut().as_mut() {
            tracker.reset();
        }
    }
}

impl Drop for NativeWindow {
    fn drop(&mut self) {
        self.destroyed();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn observers_see_committed_changes_once_and_can_read_state() {
        let (tx, events) = mpsc::channel();
        let (first, frames) = mpsc::channel();
        let mut native = NativeWindow::new(WindowNativeOptions {
            on_first_frame: Some(Box::new(move |info| first.send(info).unwrap())),
            ..Default::default()
        });
        let control = native.control.clone();
        assert_eq!(control.presentation_snapshot().window_gen, 0);
        native.observe(Box::new(move |event| {
            assert_eq!(control.state.try_lock().unwrap().event(), event);
            assert_eq!(control.presentation_snapshot(), event);
            tx.send(event).unwrap();
        }));
        native.destroyed();
        native.fullscreen(true);
        assert!(events.try_recv().is_err());
        native.created(None, false).unwrap();
        let created = events.try_recv().unwrap();
        assert!(created.window_gen > 0 && created.window_created);
        assert_eq!(created.hwnd, None);
        native.fullscreen(false);
        native.fullscreen(true);
        native.fullscreen(true);
        native.presented(8, 6);
        native.presented(8, 6);
        assert!(frames.try_recv().unwrap().fullscreen_presented);
        assert!(frames.try_recv().is_err());
        assert_eq!(
            events.try_recv().unwrap(),
            WindowStateEvent {
                fullscreen: true,
                ..created
            }
        );
        native.destroyed();
        native.destroyed();
        assert_eq!(
            events.try_recv().unwrap(),
            WindowStateEvent {
                window_created: false,
                ..created
            }
        );
        assert!(events.try_recv().is_err());
        native.created(None, false).unwrap();
        assert!(events.try_recv().unwrap().window_gen > created.window_gen);
        assert!(!native.control.snapshot().first_frame_presented);
        native.presented(8, 6);
        assert!(!frames.try_recv().unwrap().fullscreen_presented);
        drop(native);
        assert!(!events.try_recv().unwrap().window_created);
        assert!(events.try_recv().is_err());
    }
}
