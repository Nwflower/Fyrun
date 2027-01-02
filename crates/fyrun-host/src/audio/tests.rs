#![cfg(test)]
use super::engine::AudioDevice;
use super::ring::{CAPTURE_FRAMES, CaptureRing};
use super::{
    HostAudioDirection as Direction, HostAudioFormat as Format, HostAudioStats, HostAudioStream,
};
use fyrun_types::VmmError;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::thread;

const FORMAT: Format = Format {
    sample_rate_hz: 48000,
    channels: 2,
    bits_per_sample: 16,
};

#[derive(Default)]
struct State {
    opens: AtomicUsize,
    closes: AtomicUsize,
    drops: AtomicUsize,
    writable: AtomicUsize,
    packets: Mutex<VecDeque<Vec<u8>>>,
    fail_close: AtomicBool,
    fail_capture: AtomicBool,
}

struct Fake {
    state: Arc<State>,
    frame: usize,
    owner: thread::ThreadId,
}

impl AudioDevice for Fake {
    fn write(&mut self, pcm: &[u8]) -> Result<usize, VmmError> {
        assert_eq!(thread::current().id(), self.owner);
        assert_eq!(pcm.len() % self.frame, 0);
        let frames = (pcm.len() / self.frame).min(self.state.writable.load(SeqCst));
        self.state.writable.fetch_sub(frames, SeqCst);
        Ok(frames)
    }

    fn capture(
        &mut self,
        ring: &mut CaptureRing,
        stats: &mut HostAudioStats,
    ) -> Result<bool, VmmError> {
        assert_eq!(thread::current().id(), self.owner);
        if self.state.fail_capture.swap(false, SeqCst) {
            return Err(VmmError::Device("capture fault".into()));
        }
        if let Some(packet) = self.state.packets.lock().unwrap().pop_front() {
            ring.push(&packet, stats);
            return Ok(true);
        }
        Ok(false)
    }

    fn close(&mut self) -> Result<(), VmmError> {
        assert_eq!(thread::current().id(), self.owner);
        self.state.closes.fetch_add(1, SeqCst);
        if self.state.fail_close.swap(false, SeqCst) {
            return Err(VmmError::Device("close fault".into()));
        }
        Ok(())
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        assert_eq!(thread::current().id(), self.owner);
        self.state.drops.fetch_add(1, SeqCst);
    }
}

fn worker() -> (HostAudioStream, Arc<State>) {
    let state = Arc::new(State::default());
    let shared = state.clone();
    let stream = HostAudioStream::spawn(move |_, format| {
        assert_eq!(thread::current().name(), Some("reims-host-audio"));
        let opens = shared.opens.fetch_add(1, SeqCst);
        assert_eq!(shared.closes.load(SeqCst), opens);
        assert_eq!(shared.drops.load(SeqCst), opens);
        Ok(Box::new(Fake {
            state: shared.clone(),
            owner: thread::current().id(),
            frame: format.frame_bytes(),
        }))
    })
    .unwrap();
    (stream, state)
}

#[test]
fn validates_every_supported_tuple_and_rejects_invalid_fields() {
    for channels in [1, 2] {
        for bits_per_sample in [16, 32] {
            for sample_rate_hz in [44100, 48000] {
                let format = Format {
                    channels,
                    bits_per_sample,
                    sample_rate_hz,
                };
                format.validate().unwrap();
                assert_eq!(
                    format.frame_bytes(),
                    (channels * bits_per_sample / 8) as usize
                );
            }
        }
    }
    for channels in [0, 3, 8, 255] {
        assert!(Format { channels, ..FORMAT }.validate().is_err());
    }
    for bits_per_sample in [0, 8, 24, 64] {
        assert!(
            Format {
                bits_per_sample,
                ..FORMAT
            }
            .validate()
            .is_err()
        );
    }
    for sample_rate_hz in [0, 8000, 44099, 48001, 96000] {
        assert!(
            Format {
                sample_rate_hz,
                ..FORMAT
            }
            .validate()
            .is_err()
        );
    }
}

#[test]
fn playback_floors_frames_backpressures_then_resumes() {
    let (stream, state) = worker();
    stream.open(Direction::Output, FORMAT).unwrap();
    state.writable.store(3, SeqCst);
    assert_eq!(stream.write_frames(&[1; 3]).unwrap(), 0);
    assert_eq!(stream.write_frames(&[1; 11]).unwrap(), 2);
    assert_eq!(stream.write_frames(&[1; 8]).unwrap(), 1);
    assert_eq!(stream.write_frames(&[1; 8]).unwrap(), 0);
    state.writable.store(2, SeqCst);
    assert_eq!(stream.write_frames(&[2; 8]).unwrap(), 2);
    let stats = stream.stats().unwrap();
    assert_eq!(stats.output_buffer_full, 1);
    assert_eq!(stats.output_frames, 5);
}

#[test]
fn capture_preserves_latest_whole_frames_and_untouched_tail() {
    let (stream, state) = worker();
    let packet: Vec<_> = (0..CAPTURE_FRAMES as u32)
        .flat_map(u32::to_le_bytes)
        .collect();
    state
        .packets
        .lock()
        .unwrap()
        .extend([packet, vec![0xee; 9]]);
    stream.open(Direction::Input, FORMAT).unwrap();
    let mut dst = [0xff; 7];
    assert_eq!(stream.read_frames(&mut dst[..3]).unwrap(), 0);
    assert_eq!(stream.read_frames(&mut dst).unwrap(), 1);
    assert_eq!(&dst, &[2, 0, 0, 0, 255, 255, 255]);
    let mut rest = vec![0; CAPTURE_FRAMES * 4];
    assert_eq!(stream.read_frames(&mut rest).unwrap(), CAPTURE_FRAMES - 1);
    assert_eq!(&rest[rest.len() - 12..rest.len() - 4], &[0xee; 8]);
    assert_eq!(stream.read_frames(&mut dst).unwrap(), 0);
    assert_eq!(stream.stats().unwrap().capture_overruns, 1);
    assert_eq!(stream.stats().unwrap().input_frames, CAPTURE_FRAMES as u64);
}

#[test]
fn oversized_capture_packet_never_expands_ring() {
    let (stream, state) = worker();
    let packet: Vec<_> = (0..CAPTURE_FRAMES as u32 * 3)
        .flat_map(u32::to_le_bytes)
        .collect();
    state.packets.lock().unwrap().push_back(packet.clone());
    stream.open(Direction::Input, FORMAT).unwrap();
    let mut dst = vec![0; packet.len()];
    assert_eq!(stream.read_frames(&mut dst).unwrap(), CAPTURE_FRAMES);
    assert_eq!(&dst[..CAPTURE_FRAMES * 4], &packet[CAPTURE_FRAMES * 8..]);
    assert_eq!(stream.read_frames(&mut dst).unwrap(), 0);
    assert_eq!(stream.stats().unwrap().capture_overruns, 1);
}

#[test]
fn reopen_closes_first_discards_capture_and_enforces_direction() {
    let (stream, state) = worker();
    state.packets.lock().unwrap().push_back(vec![7; 16]);
    stream.open(Direction::Input, FORMAT).unwrap();
    assert!(stream.write_frames(&[]).is_err());
    assert_eq!(stream.read_frames(&mut [0; 4]).unwrap(), 1);
    stream.open(Direction::Output, FORMAT).unwrap();
    assert!(stream.read_frames(&mut []).is_err());
    stream.open(Direction::Input, FORMAT).unwrap();
    assert_eq!(stream.read_frames(&mut [0; 4]).unwrap(), 0);
    assert!(
        stream
            .open(
                Direction::Input,
                Format {
                    channels: 0,
                    ..FORMAT
                }
            )
            .is_err()
    );
    assert!(stream.read_frames(&mut [0; 4]).is_err());
    assert!(stream.write_frames(&[0; 4]).is_err());
    stream.close().unwrap();
    stream.close().unwrap();
    assert_eq!(state.closes.load(SeqCst), 3);
}

#[test]
fn read_and_shutdown_propagate_device_errors_and_still_join() {
    let (stream, state) = worker();
    state.fail_capture.store(true, SeqCst);
    stream.open(Direction::Input, FORMAT).unwrap();
    assert!(
        stream
            .read_frames(&mut [0; 4])
            .unwrap_err()
            .to_string()
            .contains("capture fault")
    );
    state.fail_close.store(true, SeqCst);
    assert!(
        stream
            .shutdown()
            .unwrap_err()
            .to_string()
            .contains("close fault")
    );
    assert_eq!(state.drops.load(SeqCst), 1);
    stream.shutdown().unwrap();
}

#[test]
fn shutdown_and_drop_join_worker_and_release_factory() {
    for explicit in [true, false] {
        let (stream, state) = worker();
        stream.open(Direction::Output, FORMAT).unwrap();
        if explicit {
            thread::scope(|scope| {
                for _ in 0..4 {
                    scope.spawn(|| {
                        stream.shutdown().unwrap();
                        assert_eq!(Arc::strong_count(&state), 1);
                    });
                }
            });
            assert!(stream.open(Direction::Output, FORMAT).is_err());
        }
        drop(stream);
        assert_eq!(state.closes.load(SeqCst), 1);
        assert_eq!(state.drops.load(SeqCst), 1);
        assert_eq!(Arc::strong_count(&state), 1);
    }
}

#[cfg(windows)]
#[test]
fn com_enumerator_balances_nested_mta_and_rejects_sta() {
    use super::windows::com::ComApartment;
    use windows_sys::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize,
    };
    thread::spawn(|| {
        let first = ComApartment::init().unwrap();
        let nested = ComApartment::init().unwrap();
        drop(nested.enumerator().unwrap());
        drop(nested);
        drop(first.enumerator().unwrap());
        drop(first);
        // SAFETY: Fresh test thread with both preceding MTA guards dropped.
        let hr = unsafe { CoInitializeEx(std::ptr::null_mut(), COINIT_APARTMENTTHREADED as u32) };
        assert_eq!(hr, 0, "unbalanced MTA initialization");
        let rejected = ComApartment::init();
        // SAFETY: Balance exactly the successful STA initialization on this test thread.
        unsafe { CoUninitialize() };
        assert!(
            matches!(rejected, Err(VmmError::Device(msg)) if msg.contains("RPC_E_CHANGED_MODE"))
        );
    })
    .join()
    .unwrap();
}

#[cfg(windows)]
#[test]
fn wasapi_silent_packets_ignore_pointer_and_count_discontinuities() {
    use windows_sys::Win32::Media::Audio::{
        AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT,
    };
    let mut ring = CaptureRing::new(FORMAT);
    let mut stats = HostAudioStats::default();
    let flags = (AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY | AUDCLNT_BUFFERFLAGS_SILENT) as u32;
    let packet = [9u8; 4];
    // SAFETY: The first packet is a live array. The second is silent and needs no data.
    unsafe {
        assert!(ring.append_wasapi(packet.as_ptr(), packet.len(), 0, &mut stats));
        assert!(ring.append_wasapi(std::ptr::null(), 8, flags, &mut stats));
    }
    assert_eq!(ring.read(12), [9, 9, 9, 9, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(stats.capture_discontinuities, 1);
}

#[cfg(windows)]
#[test]
fn wasapi_invalidated_service_restart_and_missing_endpoint_retry() {
    use super::recovery::Endpoint;
    use super::windows::com::check;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Media::Audio::{
        AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_SERVICE_NOT_RUNNING,
    };
    for hr in [AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_SERVICE_NOT_RUNNING] {
        let mut endpoint = Endpoint::new(Direction::Output, 42);
        let now = Instant::now();
        assert_eq!(
            endpoint
                .run(now, || Ok(1), |_| check("GetBuffer", hr))
                .unwrap(),
            None
        );
        assert!(endpoint.current.is_none());
        let later = now + Duration::from_millis(50);
        assert_eq!(
            endpoint
                .run(
                    later,
                    || {
                        check("GetDefaultAudioEndpoint", 0x80070490u32 as i32)?;
                        Ok(2)
                    },
                    |d| Ok(*d)
                )
                .unwrap(),
            None
        );
        assert_eq!(
            endpoint
                .run(later + Duration::from_millis(99), || Ok(3), |d| Ok(*d))
                .unwrap(),
            None
        );
        assert_eq!(
            endpoint
                .run(later + Duration::from_millis(100), || Ok(4), |d| Ok(*d))
                .unwrap(),
            Some(4)
        );
        assert!(
            endpoint
                .run(later, || Ok(5), |_| check("GetBuffer", -1))
                .is_err()
        );
    }

    let mut missing = Endpoint::<u32>::unavailable(
        Direction::Input,
        fyrun_types::VmmError::Device("missing microphone".into()),
    );
    let t0 = Instant::now();
    assert_eq!(missing.run(t0, || Ok(9), |d| Ok(*d)).unwrap(), None);
    assert_eq!(
        missing
            .run(t0 + Duration::from_millis(60), || Ok(9), |d| Ok(*d))
            .unwrap(),
        Some(9)
    );
}

#[cfg(windows)]
#[test]
fn missing_capture_retries_do_not_interrupt_playback() {
    use super::recovery::Endpoint;
    use super::windows::com::check;
    use std::time::{Duration, Instant};

    let missing = || check("GetDefaultAudioEndpoint", 0x80070490u32 as i32);
    let mut capture = Endpoint::unavailable(Direction::Input, missing().unwrap_err().into());
    let mut playback = Endpoint::new(Direction::Output, 0);
    let start = Instant::now();
    for (n, ms) in [60, 160, 360].into_iter().enumerate() {
        let now = start + Duration::from_millis(ms);
        assert_eq!(
            capture
                .run(now, missing, |_| panic!("no microphone"))
                .unwrap(),
            None::<()>
        );
        assert_eq!(
            playback
                .run(
                    now,
                    || panic!("playback reopened"),
                    |frames| {
                        *frames += 480;
                        Ok(*frames)
                    }
                )
                .unwrap(),
            Some(480 * (n + 1))
        );
    }
}
