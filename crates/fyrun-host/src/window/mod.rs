//! Native host display window primitives (Win32 GDI on Windows, Wayland and X11 on Linux).
//!
//! Layer 2 (`fyrun-host`) owns the host window loop, agent cursor overlay and asynchronous input
//! mailbox. Callers provide a [`WindowFrameSource`] (latest RGBA frame) and a [`WindowInputSink`]
//! (tablet pointer / scroll / evdev key events) so this crate never depends on `fyrun-devices`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use fyrun_types::VmmError;

pub mod cursor;
pub mod hotkey;
pub mod input;
mod native;
pub use hotkey::{ExitHotkeySpec, HotkeyTracker};
pub use native::{FirstFrameInfo, WindowNativeOptions, WindowPresentationState, WindowStateEvent};
use native::{NativeWindow, WindowControl};
pub mod overlay;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

pub use cursor::{AgentCursorOverlay, AgentCursorState};
pub use input::{AsyncInputQueue, UiInputEvent, scale_client_to_tablet, win32_lparam_to_evdev};
pub use overlay::{FrameDedup, blend_pixel_bgra, draw_agent_cursor_bgra, rgba_to_bgra};

/// Maximum absolute coordinate reported by the VirtIO tablet input device (`0..=32767`).
pub const TABLET_ABS_MAX: u32 = 32_767;

/// Best-effort native window title update for a Win32 HWND owned by a native GPU library.
#[cfg(windows)]
pub fn set_window_title(hwnd: u64, title: &str) {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::SetWindowTextW;

    if hwnd == 0 || title.is_empty() {
        return;
    }
    let wide: Vec<u16> = OsStr::new(title)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `hwnd` is a live native HWND provided by the window_created callback and `wide` is NUL-terminated.
    unsafe {
        let _ = SetWindowTextW(hwnd as usize as HWND, wide.as_ptr());
    }
}

/// Best-effort native window title update (no-op on non-Windows hosts).
#[cfg(not(windows))]
pub fn set_window_title(_hwnd: u64, _title: &str) {}

/// Immutable RGBA framebuffer snapshot published by a [`WindowFrameSource`].
#[derive(Clone, Debug)]
pub struct FrameSnapshot {
    pub width: u32,
    pub height: u32,
    pub generation: u64,
    pub rgba: Arc<Vec<u8>>,
}

/// Pulls the latest guest framebuffer frame without blocking the UI thread on VM locks.
pub trait WindowFrameSource: Send + Sync {
    /// Returns the latest published frame, or `None` while no frame is available.
    fn latest_frame(&self) -> Option<FrameSnapshot>;
}

/// Receives translated guest input events from the window's asynchronous input worker.
pub trait WindowInputSink: Send + Sync {
    /// Forwards an absolute tablet pointer position (`0..=TABLET_ABS_MAX`) and button mask.
    fn pointer(&self, x: u32, y: u32, buttons: u8);
    /// Forwards wheel steps (positive scrolls up, negative scrolls down).
    fn scroll(&self, delta: i32);
    /// Forwards a Linux `evdev` key code transition.
    fn key(&self, evdev_code: u16, pressed: bool);
    /// Called on the input worker when critical events were dropped because the queue was full.
    ///
    /// `total_dropped` is the cumulative number of rejected critical events.
    fn on_input_dropped(&self, _total_dropped: u64) {}
}

/// Configuration for [`run_display_window`] and [`WindowThread::spawn`].
pub struct WindowConfig {
    pub title: String,
    pub initial_width: u32,
    pub initial_height: u32,
    pub frame_source: Arc<dyn WindowFrameSource>,
    pub input_sink: Arc<dyn WindowInputSink>,
    pub agent_cursor: Arc<Mutex<AgentCursorState>>,
    pub stop: Arc<AtomicBool>,
    pub on_close: Box<dyn FnMut() + Send>,
}

impl WindowConfig {
    pub(crate) fn validate(&self) -> Result<(), VmmError> {
        if self.initial_width == 0 || self.initial_height == 0 {
            return Err(VmmError::InvalidConfig(format!(
                "window dimensions must be non-zero (got {}x{})",
                self.initial_width, self.initial_height
            )));
        }
        if i32::try_from(self.initial_width).is_err() || i32::try_from(self.initial_height).is_err()
        {
            return Err(VmmError::InvalidConfig(format!(
                "window dimensions exceed Win32 i32 range (got {}x{})",
                self.initial_width, self.initial_height
            )));
        }
        Ok(())
    }
}

/// How the display window loop ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowOutcome {
    /// The window received `WM_CLOSE` (the user closed it).
    Closed,
    /// The `stop` flag was raised (directly or through [`WindowThread::stop`]).
    Stopped,
    /// No native presentation backend was available; callers may continue headless.
    HeadlessUnavailable { reason: &'static str },
}

/// Runs the native display window loop on the calling thread until closed or stopped.
pub fn run_display_window(config: WindowConfig) -> Result<WindowOutcome, VmmError> {
    run_display_window_with_options(config, WindowNativeOptions::default())
}

/// Runs a window with optional borderless fullscreen, hotkey and first-frame notifications.
pub fn run_display_window_with_options(
    config: WindowConfig,
    options: WindowNativeOptions,
) -> Result<WindowOutcome, VmmError> {
    config.validate()?;
    let native = NativeWindow::new(options);
    #[cfg(windows)]
    {
        windows::run_window(config, Arc::new(Mutex::new(None)), native)
    }
    #[cfg(target_os = "linux")]
    {
        linux::run_window(config, native)
    }
}

#[cfg(windows)]
pub(crate) type HwndSlot = Arc<Mutex<Option<isize>>>;

/// Handle to a dedicated window thread with bounded stop/join teardown.
pub struct WindowThread {
    control: Arc<WindowControl>,
    stop: Arc<AtomicBool>,
    input: Arc<AsyncInputQueue>,
    #[cfg(windows)]
    hwnd: HwndSlot,
    handle: Option<JoinHandle<Result<WindowOutcome, VmmError>>>,
}

impl WindowThread {
    /// Spawns the window loop on a dedicated named thread after validating the configuration.
    pub fn spawn(config: WindowConfig) -> Result<Self, VmmError> {
        Self::spawn_with_options(config, WindowNativeOptions::default())
    }

    /// Spawns a native window. Callbacks run on its UI thread.
    pub fn spawn_with_options(
        config: WindowConfig,
        options: WindowNativeOptions,
    ) -> Result<Self, VmmError> {
        Self::spawn_native(config, NativeWindow::new(options))
    }

    /// Observe creation, changes of fullscreen state and teardown on the UI thread.
    pub fn spawn_with_observer(
        config: WindowConfig,
        options: WindowNativeOptions,
        on_window_state: Box<dyn FnMut(WindowStateEvent) + Send>,
    ) -> Result<Self, VmmError> {
        let mut native = NativeWindow::new(options);
        native.observe(on_window_state);
        Self::spawn_native(config, native)
    }

    fn spawn_native(config: WindowConfig, native: NativeWindow) -> Result<Self, VmmError> {
        config.validate()?;
        let control = Arc::clone(&native.control);
        let stop = Arc::clone(&config.stop);
        let input = Arc::clone(&native.input);
        #[cfg(windows)]
        let hwnd: HwndSlot = Arc::new(Mutex::new(None));
        #[cfg(windows)]
        let thread_hwnd = Arc::clone(&hwnd);
        let handle = thread::Builder::new()
            .name("reims-host-window".into())
            .spawn(move || {
                #[cfg(windows)]
                {
                    windows::run_window(config, thread_hwnd, native)
                }
                #[cfg(target_os = "linux")]
                {
                    linux::run_window(config, native)
                }
            })
            .map_err(|err| VmmError::Device(format!("failed to spawn window thread: {err}")))?;
        Ok(Self {
            control,
            stop,
            input,
            #[cfg(windows)]
            hwnd,
            handle: Some(handle),
        })
    }

    pub fn presentation_state(&self) -> WindowPresentationState {
        self.control.snapshot()
    }

    /// Read creation, fullscreen, native handle and generation in one critical section.
    pub fn presentation_snapshot(&self) -> WindowStateEvent {
        self.control.presentation_snapshot()
    }

    /// Process-wide generation, zero before creation and retained after teardown.
    pub fn window_gen(&self) -> u64 {
        self.presentation_snapshot().window_gen
    }

    /// Asynchronously requests borderless fullscreen or restores the window.
    pub fn set_fullscreen(&self, fullscreen: bool) {
        self.control.requested.store(fullscreen, Ordering::Release);
        #[cfg(windows)]
        windows::post_wakeup(&self.hwnd, windows::WM_APP_FULLSCREEN);
    }

    /// Returns the cumulative number of critical input events rejected by the bounded queue.
    pub fn dropped_input_events(&self) -> u64 {
        self.input.dropped_events()
    }

    /// Signals the window loop to stop and wakes it immediately when an HWND exists.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        #[cfg(windows)]
        windows::post_wakeup(&self.hwnd, windows::WM_APP_STOP);
    }

    /// Waits for the window thread to finish and returns its terminal outcome.
    pub fn join(mut self) -> Result<WindowOutcome, VmmError> {
        let handle = self
            .handle
            .take()
            .ok_or_else(|| VmmError::Device("window thread already joined".into()))?;
        match handle.join() {
            Ok(result) => result,
            Err(_) => Err(VmmError::Device("window thread panicked".into())),
        }
    }
}

impl Drop for WindowThread {
    fn drop(&mut self) {
        self.stop();
        if let Some(handle) = self.handle.take() {
            match handle.join() {
                Ok(Ok(_)) => {}
                Ok(Err(err)) => eprintln!("[fyrun-host] window teardown: {err}"),
                Err(_) => eprintln!("[fyrun-host] window thread panicked during teardown"),
            }
        }
    }
}
