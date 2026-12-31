//! Asynchronous input mailbox and Win32 -> tablet/evdev input translation.

use std::collections::{BTreeSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};

use super::TABLET_ABS_MAX;

/// Main FIFO capacity. Focus releases have a separate bounded reserve.
pub const INPUT_QUEUE_CAPACITY: usize = 128;

/// Translated guest input event produced by the native window procedure.
///
/// `Pointer` is a pure pointer move (button mask unchanged); `Button` is a button press or
/// release transition at `(x, y)` and is never coalesced away by later moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiInputEvent {
    Pointer { x: u32, y: u32, buttons: u8 },
    Button { x: u32, y: u32, buttons: u8 },
    Scroll(i32),
    Key { code: u16, pressed: bool },
}

impl UiInputEvent {
    const fn is_pure_move(&self) -> bool {
        matches!(self, Self::Pointer { .. })
    }
}

/// Non-blocking input mailbox with move-coalescing so the UI thread never stalls.
pub struct AsyncInputQueue {
    inner: Mutex<InputQueueInner>,
    cv: Condvar,
    dropped_events: AtomicU64,
}

struct InputQueueInner {
    queue: VecDeque<UiInputEvent>,
    pressed: BTreeSet<u16>,
    pending_releases: VecDeque<u16>,
    closed: bool,
}

impl InputQueueInner {
    fn make_room(&mut self) -> bool {
        if self.queue.len() < INPUT_QUEUE_CAPACITY {
            return true;
        }
        if let Some(pos) = self.queue.iter().position(UiInputEvent::is_pure_move) {
            self.queue.remove(pos);
            return true;
        }
        false
    }

    // While releases remain, the FIFO is full of critical events. No new
    // presses can be accepted, so there is at most one pending up per code.
    fn promote_releases(&mut self) {
        while let Some(&code) = self.pending_releases.front() {
            if !self.make_room() {
                break;
            }
            self.pending_releases.pop_front();
            self.queue.push_back(UiInputEvent::Key {
                code,
                pressed: false,
            });
        }
    }
}

impl Default for AsyncInputQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl AsyncInputQueue {
    /// Creates an empty queue sized for a burst of pointer/key events.
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(InputQueueInner {
                queue: VecDeque::with_capacity(64),
                pressed: BTreeSet::new(),
                pending_releases: VecDeque::new(),
                closed: false,
            }),
            cv: Condvar::new(),
            dropped_events: AtomicU64::new(0),
        }
    }

    /// Enqueues `ev` with deterministic bounded-queue semantics.
    ///
    /// Only consecutive pure pointer moves with the same button mask coalesce; button
    /// transitions, scroll steps and keys are never overwritten by later events. When the queue
    /// is full, the oldest pure move is evicted first. If all 128 entries are non-movable
    /// critical events, incoming critical events are rejected and counted in
    /// [`Self::dropped_events`]. Synthetic releases use [`Self::reset_keys`] instead.
    pub fn push(&self, ev: UiInputEvent) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner.closed {
            return;
        }
        if let UiInputEvent::Pointer { buttons, .. } = ev
            && let Some(UiInputEvent::Pointer {
                buttons: last_buttons,
                ..
            }) = inner.queue.back()
            && *last_buttons == buttons
        {
            inner.queue.pop_back();
        }
        if !inner.make_room() {
            // Rejected physical transitions do not change guest key state.
            // A later reset must still release a key whose up was rejected.
            if !ev.is_pure_move() {
                self.dropped_events.fetch_add(1, Ordering::Relaxed);
            }
            return;
        }
        if let UiInputEvent::Key { code, pressed } = ev {
            if pressed {
                inner.pressed.insert(code);
            } else {
                inner.pressed.remove(&code);
            }
        }
        inner.queue.push_back(ev);
        self.cv.notify_one();
    }

    /// Schedule one release per accepted held key, even during a critical flood.
    pub fn reset_keys(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.closed || inner.pressed.is_empty() {
            return;
        }
        let keys = std::mem::take(&mut inner.pressed);
        inner.pending_releases.extend(keys);
        inner.promote_releases();
        self.cv.notify_all();
    }

    /// Number of critical events rejected because the full queue had no pure move to evict.
    ///
    /// Pure moves discarded while the queue is full of critical events are not counted.
    pub fn dropped_events(&self) -> u64 {
        self.dropped_events.load(Ordering::Relaxed)
    }

    /// Marks the queue closed and wakes every blocked consumer; queued events remain drainable.
    pub fn close(&self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.closed = true;
        self.cv.notify_all();
    }

    /// Pops the oldest event, blocking until one arrives or the queue is closed and drained.
    pub fn pop_blocking(&self) -> Option<UiInputEvent> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if let Some(ev) = inner.queue.pop_front() {
                inner.promote_releases();
                return Some(ev);
            }
            if inner.closed {
                return None;
            }
            inner = match self.cv.wait(inner) {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
        }
    }
}

/// Maps a Windows `WM_KEYDOWN`/`WM_KEYUP` `lParam` hardware scan code to a Linux `evdev` keycode.
pub fn win32_lparam_to_evdev(lparam: isize) -> Option<u16> {
    let sc = ((lparam >> 16) & 0xFF) as u16;
    let extended = ((lparam >> 24) & 1) != 0;
    if sc == 0 {
        return None;
    }
    if !extended {
        return (sc <= 88).then_some(sc);
    }
    match sc {
        0x1C => Some(96),  // KEY_KPENTER
        0x1D => Some(97),  // KEY_RIGHTCTRL
        0x35 => Some(98),  // KEY_KPSLASH
        0x37 => Some(99),  // KEY_SYSRQ
        0x38 => Some(100), // KEY_RIGHTALT
        0x47 => Some(102), // KEY_HOME
        0x48 => Some(103), // KEY_UP
        0x49 => Some(104), // KEY_PAGEUP
        0x4B => Some(105), // KEY_LEFT
        0x4D => Some(106), // KEY_RIGHT
        0x4F => Some(107), // KEY_END
        0x50 => Some(108), // KEY_DOWN
        0x51 => Some(109), // KEY_PAGEDOWN
        0x52 => Some(110), // KEY_INSERT
        0x53 => Some(111), // KEY_DELETE
        0x5B => Some(125), // KEY_LEFTMETA
        0x5C => Some(126), // KEY_RIGHTMETA
        0x5D => Some(127), // KEY_COMPOSE
        _ => None,
    }
}

/// Scales a window client pixel `(x, y)` inside `(client_w, client_h)` into `0..=TABLET_ABS_MAX`.
pub fn scale_client_to_tablet(x: i32, y: i32, client_w: i32, client_h: i32) -> (u32, u32) {
    let cw = client_w.max(1) as u64;
    let ch = client_h.max(1) as u64;
    let cx = (x.clamp(0, client_w.max(1) - 1) as u64) * u64::from(TABLET_ABS_MAX) / cw;
    let cy = (y.clamp(0, client_h.max(1) - 1) as u64) * u64::from(TABLET_ABS_MAX) / ch;
    (cx as u32, cy as u32)
}
