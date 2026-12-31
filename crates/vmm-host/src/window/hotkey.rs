//! Physical evdev chords shared by native window backends.
use vmm_contracts::VmmError;

const CTRL: u8 = 1;
const SHIFT: u8 = 2;
const ALT: u8 = 4;
const SUPER: u8 = 8;

/// A validated exit chord. Modifier order is normalized for control-plane events.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExitHotkeySpec {
    modifiers: u8,
    key: u16,
    canonical: String,
}

impl ExitHotkeySpec {
    pub fn parse(spec: &str) -> Result<Self, VmmError> {
        let invalid = || VmmError::InvalidConfig(format!("invalid exit hotkey {spec:?}"));
        let mut modifiers = 0;
        let mut primary = None;
        for token in spec.split('+').map(str::trim) {
            let bit = match token.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => CTRL,
                "shift" => SHIFT,
                "alt" => ALT,
                "super" | "meta" | "win" | "cmd" => SUPER,
                key if primary.is_none() => {
                    primary = Some(primary_key(key).ok_or_else(invalid)?);
                    continue;
                }
                _ => return Err(invalid()),
            };
            if modifiers & bit != 0 {
                return Err(invalid());
            }
            modifiers |= bit;
        }
        let (key, name) = primary.filter(|_| modifiers != 0).ok_or_else(invalid)?;
        let mut canonical = String::new();
        for (bit, label) in [
            (CTRL, "Ctrl+"),
            (ALT, "Alt+"),
            (SUPER, "Super+"),
            (SHIFT, "Shift+"),
        ] {
            if modifiers & bit != 0 {
                canonical.push_str(label);
            }
        }
        canonical.push_str(&name);
        Ok(Self {
            modifiers,
            key,
            canonical,
        })
    }

    pub fn canonical(&self) -> &str {
        &self.canonical
    }
}

fn primary_key(key: &str) -> Option<(u16, String)> {
    // Contiguous rows of evdev codes on a US physical keyboard.
    if key.len() == 1 {
        for (row, start) in [
            ("1234567890", 2),
            ("qwertyuiop", 16),
            ("asdfghjkl", 30),
            ("zxcvbnm", 44),
        ] {
            if let Some(offset) = row.find(key) {
                return Some((start + offset as u16, key.to_ascii_uppercase()));
            }
        }
    }
    let (code, name) = match key {
        "esc" | "escape" => (1, "Escape"),
        "tab" => (15, "Tab"),
        "space" => (57, "Space"),
        "enter" | "return" => (28, "Enter"),
        "backspace" => (14, "Backspace"),
        "insert" => (110, "Insert"),
        "delete" => (111, "Delete"),
        "home" => (102, "Home"),
        "end" => (107, "End"),
        "pageup" => (104, "PageUp"),
        "pagedown" => (109, "PageDown"),
        "pause" => (119, "Pause"),
        "f1" | "f2" | "f3" | "f4" | "f5" | "f6" | "f7" | "f8" | "f9" | "f10" | "f11" | "f12" => {
            let n = key[1..].parse::<u16>().ok()?;
            return Some((
                if n <= 10 { 58 + n } else { 76 + n },
                key.to_ascii_uppercase(),
            ));
        }
        _ => return None,
    };
    Some((code, name.to_owned()))
}

/// Tracks physical sides independently. A primary pressed before its modifiers
/// remains a guest key through the matching release, even across repeats.
pub struct HotkeyTracker {
    spec: ExitHotkeySpec,
    sides: u8,
    held: bool,
    latched: bool,
}

impl HotkeyTracker {
    pub fn new(spec: ExitHotkeySpec) -> Self {
        Self {
            spec,
            sides: 0,
            held: false,
            latched: false,
        }
    }

    pub fn reset(&mut self) {
        self.sides = 0;
        self.held = false;
        self.latched = false;
    }

    /// True on the initial matching press and its paired release only.
    /// A repeated down produces no new edge, even while the chord is latched.
    pub fn on_key(&mut self, evdev_code: u16, pressed: bool) -> bool {
        if evdev_code == self.spec.key {
            if !pressed {
                self.held = false;
                return std::mem::take(&mut self.latched);
            }
            if std::mem::replace(&mut self.held, true) {
                return false;
            }
            let active = (self.sides | (self.sides >> 4)) & 0xf;
            self.latched = active == self.spec.modifiers;
            return self.latched;
        }
        let bit = match evdev_code {
            29 => CTRL,
            97 => CTRL << 4,
            42 => SHIFT,
            54 => SHIFT << 4,
            56 => ALT,
            100 => ALT << 4,
            125 => SUPER,
            126 => SUPER << 4,
            _ => return false,
        };
        if pressed {
            self.sides |= bit;
        } else {
            self.sides &= !bit;
        }
        false
    }

    /// Consume latched repeats as well as both edges. Only the down edge
    /// produces a callback argument, owned so dispatch can release its borrow.
    pub(super) fn intercept(&mut self, code: u16, pressed: bool) -> (bool, Option<String>) {
        let edge = self.on_key(code, pressed);
        let swallow = edge || (code == self.spec.key && self.latched);
        (
            swallow,
            (edge && pressed).then(|| self.spec.canonical.clone()),
        )
    }
}
