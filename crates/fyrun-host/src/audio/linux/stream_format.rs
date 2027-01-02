use std::ffi::CStr;

pub fn properties(playback: bool) -> [&'static CStr; 6] {
    [
        c"media.type",
        c"Audio",
        c"media.category",
        if playback { c"Playback" } else { c"Capture" },
        c"media.role",
        c"VM",
    ]
}

pub fn disconnected(old: i32, state: i32) -> bool {
    state < 0 || (state == 0 && old > 0)
}

/// SPA_PARAM_Format object, allowing extra properties and arbitrary key order.
/// Require the five fixed scalar values offered by our EnumFormat.
pub fn matches(words: &[u32], offered: &[u32; 34]) -> bool {
    if words.len() < 4 || words[1..3] != offered[1..3] {
        return false;
    }
    let mut props = &words[4..];
    let mut mask = 0;
    while !props.is_empty() {
        if props.len() < 4 {
            return false;
        }
        let size = props[2] as usize;
        let Some((prop, rest)) = props.split_at_checked(4 + size.next_multiple_of(8) / 4) else {
            return false;
        };
        for (index, expected) in offered[4..].as_chunks::<6>().0.iter().enumerate() {
            if prop[0] == expected[0] {
                if size != 4 || prop[3..5] != expected[3..5] {
                    return false;
                }
                mask |= 1 << index;
            }
        }
        props = rest;
    }
    mask == 31
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::recovery::{Endpoint, Fault};
    use fyrun_types::VmmError;
    use std::time::{Duration, Instant};

    #[test]
    fn pipewire_routing_properties_and_negotiated_format() {
        for (output, category) in [(true, c"Playback"), (false, c"Capture")] {
            assert_eq!(
                properties(output),
                [
                    c"media.type",
                    c"Audio",
                    c"media.category",
                    category,
                    c"media.role",
                    c"VM"
                ]
            );
        }
        let offered = super::super::spa_pod::raw_audio(48000, 2, 16).unwrap().0;
        let mut actual = offered;
        actual[3] = 4;
        assert!(matches(&actual, &offered));
        assert!(!matches(&actual[..33], &offered));
        actual[26] = 44100;
        assert!(!matches(&actual, &offered));
        actual[6] = u32::MAX;
        assert!(!matches(&actual, &offered));
    }

    #[test]
    fn pipewire_disconnect_is_recoverable_and_backoff_is_bounded() {
        assert!(!disconnected(0, 0));
        assert!(!disconnected(3, 2));
        for state in [0, -1] {
            assert!(disconnected(3, state));
        }
        let mut endpoint = Endpoint::new(crate::audio::HostAudioDirection::Output, 7);
        let mut now = Instant::now();
        let lost = || Fault::Lost(VmmError::Device("daemon gone".into()));
        assert_eq!(
            endpoint
                .run(now, || Ok(8), |_| Err::<i32, _>(lost()))
                .unwrap(),
            None
        );
        for delay in [50, 100, 200, 400, 800, 1600, 2000, 2000] {
            let deadline = now + Duration::from_millis(delay);
            assert_eq!(
                endpoint
                    .run(deadline - Duration::from_millis(1), || Ok(9), |d| Ok(*d))
                    .unwrap(),
                None
            );
            now = deadline;
            assert_eq!(endpoint.run(now, || Err(lost()), |d| Ok(*d)).unwrap(), None);
        }
        now += Duration::from_secs(2);
        assert_eq!(endpoint.run(now, || Ok(10), |d| Ok(*d)).unwrap(), Some(10));
        assert!(
            endpoint
                .run(
                    now,
                    || Ok(0),
                    |_| Err::<(), _>(Fault::Fatal(VmmError::Device("bad frame".into())))
                )
                .is_err()
        );
    }
}
