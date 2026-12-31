//! spa_pod_object format for pw_stream_connect (native-endian x86-64).
#[repr(C, align(8))]
pub struct FormatPod(pub [u32; 34]);

pub fn raw_audio(rate: u32, channels: u8, bits: u8) -> Option<FormatPod> {
    const OBJECT: u32 = 15;
    const FORMAT: u32 = 0x40003;
    const ENUM_FORMAT: u32 = 3;
    const ID: u32 = 3;
    const INT: u32 = 4;
    let sample = match bits {
        16 => 0x103,
        32 => 0x10b,
        _ => return None,
    };
    let mut words = [0; 34];
    words[..4].copy_from_slice(&[128, OBJECT, FORMAT, ENUM_FORMAT]);
    // key, flags, value body length/type, scalar, padding to eight bytes.
    for (property, (key, kind, value)) in words[4..].as_chunks_mut::<6>().0.iter_mut().zip([
        (1, ID, 1), // mediaType = audio
        (2, ID, 1), // mediaSubtype = raw
        (0x10001, ID, sample),
        (0x10003, INT, rate),
        (0x10004, INT, u32::from(channels)),
    ]) {
        property.copy_from_slice(&[key, 0, 4, kind, value, 0]);
    }
    Some(FormatPod(words))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spa_object_matches_enum_format_bytes() {
        for (bits, sample, rate, channels) in [(16, 0x103, 48000, 2), (32, 0x10b, 44100, 1)] {
            let pod = raw_audio(rate, channels, bits).unwrap();
            assert_eq!(size_of_val(&pod), 136);
            assert_eq!(align_of_val(&pod), 8);
            let expected: [u32; 34] = [
                128,
                15,
                0x40003,
                3,
                1,
                0,
                4,
                3,
                1,
                0,
                2,
                0,
                4,
                3,
                1,
                0,
                0x10001,
                0,
                4,
                3,
                sample,
                0,
                0x10003,
                0,
                4,
                4,
                rate,
                0,
                0x10004,
                0,
                4,
                4,
                u32::from(channels),
                0,
            ];
            assert_eq!(pod.0.map(u32::to_ne_bytes), expected.map(u32::to_le_bytes));
        }
        assert!(raw_audio(48000, 2, 24).is_none());
    }
}
