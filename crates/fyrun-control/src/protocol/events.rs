//! Per-machine event history. Readers own their cursors and never drain the hub.

use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    sync::{Mutex, MutexGuard, PoisonError},
};

use super::MAX_LINE_BYTES;

pub const DEFAULT_EVENT_RING_CAPACITY: usize = 64;
const MAX_EVENT_RING_CAPACITY: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayFirstFrameEvent {
    pub width: u32,
    pub height: u32,
    pub frame_count: u64,
    pub window_created: bool,
    pub fullscreen_presented: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayWindowStateEvent {
    pub window_gen: u64,
    pub window_created: bool,
    pub fullscreen: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hwnd: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputHotkeyEvent {
    pub action: String,
    pub hotkey: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlEvent {
    DisplayFirstFrame(DisplayFirstFrameEvent),
    DisplayFirstFrameGen {
        event: DisplayFirstFrameEvent,
        window_gen: u64,
    },
    DisplayWindowState(DisplayWindowStateEvent),
    InputHotkey(InputHotkeyEvent),
}

struct History {
    capacity: usize,
    latest: u64,
    ring: VecDeque<ControlEvent>,
    window_gen: u64,
    first_frame: Option<(u64, ControlEvent)>,
}

impl History {
    fn push(&mut self, event: ControlEvent) -> bool {
        let Some(next) = self.latest.checked_add(1) else {
            return false;
        };
        if self.ring.len() == self.capacity {
            self.ring.pop_front();
        }
        self.ring.push_back(event);
        self.latest = next;
        true
    }
}

pub struct ControlEventHub {
    history: Mutex<History>,
}

impl Default for ControlEventHub {
    fn default() -> Self {
        Self::new()
    }
}

impl ControlEventHub {
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_EVENT_RING_CAPACITY)
    }

    /// Keep between 1 and 4096 recent events, plus the first frame.
    pub fn with_capacity(capacity: usize) -> Self {
        let capacity = capacity.clamp(1, MAX_EVENT_RING_CAPACITY);
        Self {
            history: Mutex::new(History {
                capacity,
                latest: 0,
                ring: VecDeque::with_capacity(capacity),
                window_gen: 0,
                first_frame: None,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, History> {
        self.history.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Legacy publishers share generation zero and its original wire format.
    pub fn publish_first_frame(&self, ev: DisplayFirstFrameEvent) -> bool {
        self.publish_first_frame_for_gen(0, ev)
    }

    /// Generations increase monotonically. A late callback cannot reopen an older latch.
    pub fn publish_first_frame_for_gen(&self, window_gen: u64, ev: DisplayFirstFrameEvent) -> bool {
        let mut history = self.lock();
        if window_gen < history.window_gen
            || (window_gen == history.window_gen && history.first_frame.is_some())
        {
            return false;
        }
        let event = if window_gen == 0 {
            ControlEvent::DisplayFirstFrame(ev)
        } else {
            ControlEvent::DisplayFirstFrameGen {
                event: ev,
                window_gen,
            }
        };
        if !history.push(event.clone()) {
            return false;
        }
        history.window_gen = window_gen;
        history.first_frame = Some((history.latest, event));
        true
    }

    pub fn publish_window_state(&self, ev: DisplayWindowStateEvent) -> bool {
        let mut history = self.lock();
        let window_gen = ev.window_gen;
        if window_gen < history.window_gen || !history.push(ControlEvent::DisplayWindowState(ev)) {
            return false;
        }
        if window_gen > history.window_gen {
            history.window_gen = window_gen;
            history.first_frame = None;
        }
        true
    }

    /// Reject oversized text or an exhausted sequence space without evicting an event.
    pub fn publish_hotkey(&self, action: impl Into<String>, hotkey: impl Into<String>) -> bool {
        let mut action = action.into();
        let mut hotkey = hotkey.into();
        if action.len().saturating_add(hotkey.len()) > MAX_LINE_BYTES {
            return false;
        }
        // A caller can supply a short string with a very large spare capacity.
        action.shrink_to_fit();
        hotkey.shrink_to_fit();
        self.lock()
            .push(ControlEvent::InputHotkey(InputHotkeyEvent {
                action,
                hotkey,
            }))
    }

    /// Replay an unseen first frame even if the reader fell behind the retained suffix.
    pub fn events_since(&self, cursor: u64) -> (Vec<ControlEvent>, u64) {
        let history = self.lock();
        if cursor >= history.latest {
            return (Vec::new(), cursor);
        }
        // Ring entries have contiguous sequence numbers (evicted, latest].
        let evicted = history.latest - history.ring.len() as u64;
        let skip = cursor.saturating_sub(evicted) as usize;
        let mut events = Vec::with_capacity(history.ring.len() - skip + 1);
        if let Some((seq, frame)) = &history.first_frame
            && cursor < *seq
            && *seq <= evicted
        {
            events.push(frame.clone());
        }
        events.extend(history.ring.range(skip..).cloned());
        (events, history.latest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::format_control_event;

    fn frame() -> DisplayFirstFrameEvent {
        DisplayFirstFrameEvent {
            width: 8,
            height: 6,
            frame_count: 1,
            window_created: true,
            fullscreen_presented: true,
        }
    }

    fn window(window_gen: u64, hwnd: Option<u64>) -> DisplayWindowStateEvent {
        DisplayWindowStateEvent {
            window_gen,
            window_created: hwnd.is_some(),
            fullscreen: hwnd.is_some(),
            hwnd,
        }
    }

    #[test]
    fn window_wire_and_zero_generation_compatibility() {
        let hub = ControlEventHub::new();
        assert!(hub.publish_first_frame_for_gen(0, frame()));
        assert!(!hub.publish_first_frame(frame()));
        assert!(hub.publish_window_state(window(1, Some(197124))));
        assert!(hub.publish_first_frame_for_gen(1, frame()));
        assert!(hub.publish_window_state(window(1, None)));
        let (events, cursor) = hub.events_since(0);
        assert_eq!(cursor, 4);
        assert_eq!(events[0], ControlEvent::DisplayFirstFrame(frame()));
        assert_eq!(
            format_control_event(&ControlEvent::DisplayFirstFrameGen {
                event: frame(),
                window_gen: 0,
            }),
            format_control_event(&events[0])
        );
        assert_eq!(
            format_control_event(&events[1]),
            r#"{"event":"display.window_state","window_gen":1,"window_created":true,"fullscreen":true,"hwnd":197124}"#
        );
        assert_eq!(
            format_control_event(&events[2]),
            r#"{"event":"display.first_frame","window_gen":1,"width":8,"height":6,"frame_count":1,"window_created":true,"fullscreen_presented":true}"#
        );
        assert_eq!(
            format_control_event(&events[3]),
            r#"{"event":"display.window_state","window_gen":1,"window_created":false,"fullscreen":false}"#
        );
    }

    #[test]
    fn recreation_retires_the_previous_latch_and_rejects_late_frames() {
        let hub = ControlEventHub::with_capacity(1);
        assert!(hub.publish_first_frame_for_gen(1, frame()));
        assert!(hub.publish_window_state(window(1, None)));
        assert!(!hub.publish_first_frame_for_gen(1, frame()));
        let next = window(3, Some(197124));
        assert!(hub.publish_window_state(next.clone()));
        assert!(!hub.publish_first_frame_for_gen(1, frame()));
        assert!(!hub.publish_window_state(window(1, None)));
        assert_eq!(
            hub.events_since(0),
            (vec![ControlEvent::DisplayWindowState(next)], 3)
        );
        assert!(hub.publish_first_frame_for_gen(3, frame()));
        assert!(!hub.publish_first_frame_for_gen(3, frame()));
        assert!(hub.publish_first_frame_for_gen(u64::MAX, frame()));
        assert!(!hub.publish_first_frame_for_gen(3, frame()));
        assert!(!hub.publish_first_frame(frame()));
        assert_eq!(hub.events_since(5), (vec![], 5));
    }

    #[test]
    fn connected_reader_recovers_evicted_first_frame_once() {
        let hub = ControlEventHub::with_capacity(1);
        assert!(hub.publish_hotkey("menu", "F1"));
        let (_, cursor) = hub.events_since(0);
        assert!(hub.publish_hotkey("menu", "F2"));
        assert!(hub.publish_first_frame_for_gen(7, frame()));
        assert!(hub.publish_hotkey("menu", "F3"));
        let (events, next) = hub.events_since(cursor);
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[0],
            ControlEvent::DisplayFirstFrameGen {
                event: frame(),
                window_gen: 7
            }
        );
        assert_eq!(hub.events_since(3), (events[1..].to_vec(), next));
        assert_eq!(hub.events_since(next), (vec![], next));
    }
}
