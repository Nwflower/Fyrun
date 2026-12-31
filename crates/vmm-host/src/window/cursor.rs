//! Virtual AI agent cursor state: hover isolation, user override and fade/ripple timing.

use std::time::{Duration, Instant};

use super::TABLET_ABS_MAX;

/// Window during which bare hover moves are suppressed after agent pointer activity.
pub const AGENT_HOVER_GUARD_MS: u64 = 600;
/// Time-to-live of the agent overlay after the last agent pointer event.
pub const AGENT_CURSOR_TTL_MS: u64 = 2500;
/// Duration of the expanding click ripple animation.
pub const AGENT_RIPPLE_MS: u64 = 380;
/// Cooldown during which explicit human input suppresses the agent overlay.
pub const USER_OVERRIDE_MS: u64 = 3000;

/// Visual snapshot of the AI agent's virtual pointer for rendering inside the display window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AgentCursorOverlay {
    pub x: u32,
    pub y: u32,
    pub pressed: bool,
    /// `0.0..=1.0` fade opacity for the virtual cursor.
    pub alpha: f32,
    /// Optional `0.0..=1.0` progress of an expanding click ripple animation.
    pub ripple: Option<f32>,
}

/// Shared state coordinating virtual AI pointer actions (from the control plane) with
/// physical human mouse/keyboard events on the interactive display window.
#[derive(Debug, Default)]
pub struct AgentCursorState {
    pub x: u32,
    pub y: u32,
    pub buttons: u8,
    pub last_event_at: Option<Instant>,
    pub last_click_at: Option<Instant>,
    pub last_agent_at: Option<Instant>,
    pub user_override_until: Option<Instant>,
}

impl AgentCursorState {
    /// Records an agent pointer move/button transition at tablet coordinates.
    pub fn record_agent_pointer(&mut self, x: u32, y: u32, buttons: u8, now: Instant) {
        let clicked = buttons != 0 && self.buttons == 0;
        self.x = x.min(TABLET_ABS_MAX);
        self.y = y.min(TABLET_ABS_MAX);
        self.buttons = buttons;
        self.last_event_at = Some(now);
        self.last_agent_at = Some(now);
        if clicked {
            self.last_click_at = Some(now);
        }
        self.user_override_until = None;
    }

    /// Records explicit human input, hiding the agent overlay for [`USER_OVERRIDE_MS`].
    pub fn record_user_action(&mut self, now: Instant) {
        self.buttons = 0;
        self.user_override_until = Some(now + Duration::from_millis(USER_OVERRIDE_MS));
    }

    /// Applies a deferred user action only when it is not older than the latest agent pointer event.
    ///
    /// This prevents a stale timestamp cached while the cursor mutex was held from overriding a
    /// newer agent action recorded in the meantime.
    pub fn record_user_action_if_newer(&mut self, when: Instant) {
        if let Some(agent_at) = self.last_agent_at
            && when < agent_at
        {
            return;
        }
        self.record_user_action(when);
    }

    /// Returns `true` when bare `WM_MOUSEMOVE` events from the window should be
    /// suppressed so hovering over the VM window never fights the AI agent's virtual pointer.
    pub fn should_suppress_window_hover(
        &self,
        window_focused: bool,
        user_buttons: u8,
        now: Instant,
    ) -> bool {
        // Active user drag always takes priority.
        if user_buttons != 0 {
            return false;
        }
        // Hovering over an unfocused window must never steal the guest cursor.
        if !window_focused {
            return true;
        }
        // Explicit human click/key override wins until its cooldown expires.
        if let Some(until) = self.user_override_until
            && now < until
        {
            return false;
        }
        // While the agent is mid-gesture (holding a button) or within its brief
        // post-action guard window, suppress bare hover moves.
        if self.buttons != 0 {
            return true;
        }
        if let Some(at) = self.last_event_at
            && now.saturating_duration_since(at) < Duration::from_millis(AGENT_HOVER_GUARD_MS)
        {
            return true;
        }
        false
    }

    /// Returns the overlay to render at `now`, or `None` when hidden, overridden or faded out.
    pub fn visible_overlay(&self, now: Instant) -> Option<AgentCursorOverlay> {
        if let Some(until) = self.user_override_until
            && now < until
        {
            return None;
        }
        let last = self.last_event_at?;
        let elapsed_ms = now.saturating_duration_since(last).as_millis() as u64;
        if self.buttons == 0 && elapsed_ms >= AGENT_CURSOR_TTL_MS {
            return None;
        }
        let alpha = if self.buttons != 0 || elapsed_ms < AGENT_CURSOR_TTL_MS.saturating_sub(500) {
            1.0
        } else {
            let fade_ms = elapsed_ms - (AGENT_CURSOR_TTL_MS - 500);
            (1.0 - (fade_ms as f32 / 500.0)).clamp(0.0, 1.0)
        };
        let ripple = self.last_click_at.and_then(|ct| {
            let r_ms = now.saturating_duration_since(ct).as_millis() as u64;
            (r_ms < AGENT_RIPPLE_MS).then_some(r_ms as f32 / AGENT_RIPPLE_MS as f32)
        });
        Some(AgentCursorOverlay {
            x: self.x,
            y: self.y,
            pressed: self.buttons != 0,
            alpha,
            ripple,
        })
    }
}
