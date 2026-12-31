#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]

use vmm_host::audio::HostAudioStream;

#[test]
fn public_stream_is_send_sync_and_starts_closed() {
    fn assert_traits<T: Send + Sync>() {}
    assert_traits::<HostAudioStream>();
    let stream = HostAudioStream::new().unwrap();
    assert!(stream.read_frames(&mut []).is_err());
    assert!(stream.write_frames(&[]).is_err());
    stream.shutdown().unwrap();
}

#[cfg(windows)]
#[test]
fn live_wasapi_shared_render_and_default_capture() -> Result<(), vmm_contracts::VmmError> {
    use std::thread;
    use vmm_contracts::VmmError;
    use vmm_host::audio::{HostAudioDirection, HostAudioFormat};
    let stream = HostAudioStream::new()?;
    let format = HostAudioFormat {
        sample_rate_hz: 48000,
        channels: 2,
        bits_per_sample: 16,
    };
    'render: for channels in [1, 2] {
        for bits_per_sample in [16, 32] {
            for sample_rate_hz in [44100, 48000] {
                let output = HostAudioFormat {
                    channels,
                    bits_per_sample,
                    sample_rate_hz,
                };
                match stream.open(HostAudioDirection::Output, output) {
                    Ok(()) => {}
                    Err(VmmError::Device(msg))
                        if msg == "GetDefaultAudioEndpoint: HRESULT 0x80070490"
                            && std::env::var_os("REIMS_REQUIRE_AUDIO_HW").is_none() =>
                    {
                        eprintln!("UNCOVERED_PLATFORM: no active default render endpoint ({msg})");
                        break 'render;
                    }
                    Err(e) => return Err(e),
                }
                let written = stream.write_frames(&vec![0; 480 * output.frame_bytes()])?;
                assert!((1..=480).contains(&written));
                eprintln!("WASAPI output: {output:?}, {written} frames");
            }
        }
    }
    stream.close()?;
    match stream.open(HostAudioDirection::Input, format) {
        Ok(()) => {
            let mut buf = [0; 1920];
            let mut read = 0;
            for _ in 0..40 {
                read = stream.read_frames(&mut buf)?;
                if read > 0 {
                    break;
                }
                thread::sleep(std::time::Duration::from_millis(10));
            }
            assert!((1..=480).contains(&read));
            eprintln!("WASAPI input: {read} frames");
            stream.close()?;
        }
        Err(VmmError::Device(msg)) if msg == "GetDefaultAudioEndpoint: HRESULT 0x80070490" => {
            eprintln!("UNCOVERED_PLATFORM: no active default capture endpoint ({msg})");
        }
        Err(e) => return Err(e),
    }
    stream.shutdown()
}
