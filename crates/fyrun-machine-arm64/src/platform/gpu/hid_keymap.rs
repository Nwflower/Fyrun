//! USB HID Keyboard/Keypad page (0x07) to Linux input-event codes.

pub(in crate::platform) fn hid_usage_to_evdev(usage: u16) -> Option<u16> {
    const LETTERS: [u16; 26] = [
        30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17,
        45, 21, 44,
    ];
    const ENTER_TO_CAPS: [u16; 18] = [
        28, 1, 14, 15, 57, 12, 13, 26, 27, 43, 43, 39, 40, 41, 51, 52, 53, 58,
    ];
    const PRINT_TO_UP: [u16; 13] = [
        99, 70, 119, 110, 102, 104, 111, 107, 109, 106, 105, 108, 103,
    ];
    const KEYPAD: [u16; 17] = [
        69, 98, 55, 74, 78, 96, 79, 80, 81, 75, 76, 77, 71, 72, 73, 82, 83,
    ];
    const MODIFIERS: [u16; 8] = [29, 42, 56, 125, 97, 54, 100, 126];

    Some(match usage {
        0x04..=0x1d => LETTERS[usize::from(usage - 0x04)],
        0x1e..=0x27 => 2 + (usage - 0x1e), // 1 through 0
        0x28..=0x39 => ENTER_TO_CAPS[usize::from(usage - 0x28)],
        0x3a..=0x43 => 59 + (usage - 0x3a), // F1–F10
        0x44 => 87,
        0x45 => 88,
        0x46..=0x52 => PRINT_TO_UP[usize::from(usage - 0x46)],
        0x53..=0x63 => KEYPAD[usize::from(usage - 0x53)],
        0x64 => 86,                          // non-US backslash
        0x65 => 127,                         // compose
        0x66 => 116,                         // power
        0x67 => 117,                         // keypad equal
        0x68..=0x73 => 183 + (usage - 0x68), // F13–F24
        0x87..=0x8b => [89, 93, 124, 92, 94][usize::from(usage - 0x87)], // Japanese
        0xe0..=0xe7 => MODIFIERS[usize::from(usage - 0xe0)],
        _ => return None,
    })
}

pub(in crate::platform) fn evdev_to_hid_usage(code: u16) -> Option<u8> {
    (0x04u16..=0xe7)
        .find(|&usage| hid_usage_to_evdev(usage) == Some(code))
        .map(|usage| usage as u8)
}

#[cfg(test)]
mod tests {
    use super::{evdev_to_hid_usage, hid_usage_to_evdev};

    #[test]
    fn evdev_to_hid_round_trips_navigation_and_modifiers() {
        for (evdev, hid) in [
            (28, 0x28),  // Enter
            (108, 0x51), // Down
            (103, 0x52), // Up
            (16, 0x14),  // Q
            (125, 0xe3), // Left GUI / Cmd
        ] {
            assert_eq!(evdev_to_hid_usage(evdev), Some(hid));
            assert_eq!(hid_usage_to_evdev(u16::from(hid)), Some(evdev));
        }
    }

    #[test]
    fn keyboard_page_groups() {
        for (first, codes) in [
            (0x04, &[30, 48, 46][..]),
            (0x1d, &[44, 2, 3]),
            (0x27, &[11, 28, 1, 14, 15, 57]),
            (0x31, &[43, 43, 39, 40]),
            (0x39, &[58, 59]),
            (0x43, &[68, 87, 88, 99, 70, 119]),
            (0x49, &[110, 102, 104, 111, 107, 109, 106, 105, 108, 103]),
            (0x53, &[69, 98, 55, 74, 78, 96, 79]),
            (0x62, &[82, 83, 86, 127, 116, 117, 183]),
            (0x73, &[194]),
            (0x87, &[89, 93, 124, 92, 94]),
            (0xe0, &[29, 42, 56, 125, 97, 54, 100, 126]),
        ] {
            for (usage, &code) in (first..).zip(codes) {
                assert_eq!(hid_usage_to_evdev(usage), Some(code), "usage {usage:#x}");
            }
        }
    }

    #[test]
    fn only_supported_usages_produce_valid_virtio_keys() {
        for usage in 0..=u16::MAX {
            let key = hid_usage_to_evdev(usage);
            assert_eq!(
                key.is_some(),
                matches!(usage, 0x04..=0x73 | 0x87..=0x8b | 0xe0..=0xe7)
            );
            assert!(key.is_none_or(|code| (1..=248).contains(&code)));
        }
    }
}
