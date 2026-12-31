//! The v1 VirtIO sound contract uses IEEE binary32 at 32 bits. Host audio
//! takes signed integers. Both sides use interleaved little-endian frames.
use vmm_host::audio::HostAudioFormat;

const SCALE: f32 = 2_147_483_648.0;

pub fn whole_bytes(format: HostAudioFormat, len: usize) -> usize {
    let frame = format.frame_bytes();
    // Bound per-call conversion work, even for a very long guest period.
    len.min(4096 * frame) / frame * frame
}

pub fn playback(pcm: &[u8]) -> Vec<u8> {
    pcm.as_chunks::<4>()
        .0
        .iter()
        .flat_map(|b| {
            let x = f32::from_le_bytes(*b);
            // Rust's saturating conversion clips both infinities and maps NaN to silence.
            ((x * SCALE).round() as i32).to_le_bytes()
        })
        .collect()
}

pub fn capture(pcm: &mut [u8]) {
    for sample in pcm.as_chunks_mut::<4>().0 {
        *sample = (i32::from_le_bytes(*sample) as f32 / SCALE).to_le_bytes();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn clipping_silence_and_round_trip() {
        let input = [
            -2.,
            -1.,
            -0.5,
            0.,
            1. / SCALE,
            0.25,
            1.,
            f32::INFINITY,
            f32::NAN,
        ];
        let mut bytes = playback(input.map(f32::to_le_bytes).as_flattened());
        assert_eq!(
            bytes,
            [
                i32::MIN,
                i32::MIN,
                -(1 << 30),
                0,
                1,
                1 << 29,
                i32::MAX,
                i32::MAX,
                0
            ]
            .map(i32::to_le_bytes)
            .as_flattened()
        );
        capture(&mut bytes);
        assert_eq!(
            bytes,
            [-1., -1., -0.5, 0., 1. / SCALE, 0.25, 1., 1., 0.]
                .map(f32::to_le_bytes)
                .as_flattened()
        );
    }
    #[test]
    fn stereo_s16_and_float_never_split_frames() {
        for bits in [16, 32] {
            let format = HostAudioFormat {
                bits_per_sample: bits,
                channels: 2,
                sample_rate_hz: 48000,
            };
            let stride = format.frame_bytes();
            assert_eq!(whole_bytes(format, stride - 1), 0);
            assert_eq!(whole_bytes(format, 2 * stride + 1), 2 * stride);
            assert_eq!(whole_bytes(format, usize::MAX), 4096 * stride);
        }
    }
}
