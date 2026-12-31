//! Policy shared by the native loop and cross-host tests.
#[derive(Debug, PartialEq, Eq)]
pub enum Backend {
    Wayland,
    X11,
}

pub fn order(wayland: bool, x11: bool) -> impl Iterator<Item = Backend> {
    wayland
        .then_some(Backend::Wayland)
        .into_iter()
        .chain(x11.then_some(Backend::X11))
}

pub fn evdev(keycode: u32) -> Option<u16> {
    u8::try_from(keycode).ok()?.checked_sub(8).map(u16::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selectors_and_x11_keycodes() {
        use Backend::*;
        for (wayland, x, expected) in [
            (true, true, vec![Wayland, X11]),
            (true, false, vec![Wayland]),
            (false, true, vec![X11]),
            (false, false, vec![]),
        ] {
            assert_eq!(order(wayland, x).collect::<Vec<_>>(), expected);
        }
        for (code, expected) in [
            (7, None),
            (8, Some(0)),
            (38, Some(30)),
            (255, Some(247)),
            (256, None),
        ] {
            assert_eq!(evdev(code), expected);
        }
    }
}
